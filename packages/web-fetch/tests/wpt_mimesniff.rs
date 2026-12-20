//! WPT `mimesniff/mime-types/parsing.any.js` (the Request/Response half; Blob and File
//! types belong to the File API) and `fetch/content-type/response.window.js` (the
//! `fetch()` and Request/Response halves).

mod common;

use bmux_web_fetch::headers::{Guard, Headers, isomorphic_encode};
use bmux_web_fetch::{HeaderList, MimeType, Request};
use serde_json::Value;

/// The harness's `isByteCompatible`.
fn compatibility(input: &str) -> &'static str {
    let ws = |c: char| matches!(c, '\t' | ' ' | '\n' | '\r');
    if input.starts_with(ws) || input.ends_with(ws) {
        return "header-value-incompatible";
    }
    for c in input.encode_utf16() {
        if c > 0xFF {
            return "incompatible";
        }
        if matches!(c, 0x00 | 0x0A | 0x0D) {
            return "header-value-error";
        }
    }
    "compatible"
}

fn has_comma_outside_quotes(input: &str) -> bool {
    let chars: Vec<char> = input.chars().collect();
    let mut quoted = false;
    let mut i = 0;
    while i < chars.len() {
        if quoted {
            if chars[i] == '\\' {
                i += 1;
            } else if chars[i] == '"' {
                quoted = false;
            }
        } else if chars[i] == '"' {
            quoted = true;
        } else if chars[i] == ',' {
            return true;
        }
        i += 1;
    }
    false
}

struct Tally {
    total: usize,
    failures: Vec<String>,
}

fn run_parsing(file: &str, json: &str, tally: &mut Tally) {
    let tests: Vec<Value> = serde_json::from_str(json).unwrap();
    for test in tests.iter().filter(|t| t.is_object()) {
        let input = test["input"].as_str().unwrap();
        let output = test["output"].as_str().unwrap_or("");
        // The parser itself.
        tally.total += 1;
        let parsed = MimeType::parse(input)
            .map(|m| m.serialize())
            .unwrap_or_default();
        if parsed != output {
            tally
                .failures
                .push(format!("{file} parse {input:?}: {parsed:?} != {output:?}"));
        }
        let compat = compatibility(input);
        if compat == "header-value-incompatible" || has_comma_outside_quotes(input) {
            continue;
        }
        // new Request / new Response with a Content-Type header, then .blob().type.
        tally.total += 1;
        let result = match isomorphic_encode(input) {
            None => Err("TypeError (ByteString)"),
            Some(value) => {
                let mut headers = Headers::new(Guard::Request);
                headers
                    .append("Content-Type", &value)
                    .map(|()| {
                        headers
                            .list()
                            .extract_mime_type()
                            .map(|m| m.serialize())
                            .unwrap_or_default()
                    })
                    .map_err(|_| "TypeError (header value)")
            }
        };
        let ok = match (compat, &result) {
            ("incompatible" | "header-value-error", Err(_)) => true,
            ("compatible", Ok(blob_type)) => blob_type == output,
            _ => false,
        };
        if !ok {
            tally.failures.push(format!(
                "{file} Request/Response {input:?}: {result:?}, expected {output:?} ({compat})"
            ));
        }
    }
}

#[test]
fn mime_type_parsing() {
    let mut tally = Tally {
        total: 0,
        failures: Vec::new(),
    };
    run_parsing(
        "mime-types.json",
        include_str!("wpt/mimesniff/mime-types.json"),
        &mut tally,
    );
    run_parsing(
        "generated-mime-types.json",
        include_str!("wpt/mimesniff/generated-mime-types.json"),
        &mut tally,
    );
    println!(
        "mimesniff parsing: {}/{} passed",
        tally.total - tally.failures.len(),
        tally.total
    );
    assert!(
        tally.failures.is_empty(),
        "{} failures:\n{}",
        tally.failures.len(),
        tally.failures.join("\n")
    );
}

#[test]
fn content_type_extraction() {
    let tests: Vec<Value> =
        serde_json::from_str(include_str!("wpt/content-type/content-types.json")).unwrap();
    let h = common::harness();
    let mut total = 0;
    let mut failures = Vec::new();
    for (index, test) in tests.iter().enumerate() {
        let values: Vec<String> = test["contentType"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let expected = test["mimeType"].as_str().unwrap();
        // fetch() with separate and combined response headers, over the network.
        for combined in [false, true] {
            total += 1;
            let path = format!("/content-type/{index}/{combined}");
            // As `resources/content-type.py` answers.
            let mut headers = vec![("X-Content-Type-Options".to_string(), "nosniff".to_string())];
            if combined {
                headers.push(("Content-Type".to_string(), values.join(", ")));
            } else {
                headers.extend(
                    values
                        .iter()
                        .map(|v| ("Content-Type".to_string(), v.clone())),
                );
            }
            let header_refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect();
            h.net.serve(
                "https://web-platform.test",
                &path,
                200,
                &header_refs,
                b"<b>hi</b>\n",
            );
            let request = Request::from_script(
                common::url(&format!("https://web-platform.test{path}")),
                common::client("https://web-platform.test/fetch/content-type/response.window.html"),
            );
            let response = h.fetcher.fetch(request);
            let actual = response
                .header_list
                .extract_mime_type()
                .map(|m| m.serialize())
                .unwrap_or_default();
            if actual != expected {
                failures.push(format!(
                    "fetch() {values:?} combined={combined}: {actual:?} != {expected:?}"
                ));
            }
        }
        // new Request / new Response with headers appended one by one.
        for _ in ["Request", "Response"] {
            total += 1;
            let mut list = HeaderList::new();
            for value in &values {
                list.append("Content-Type", value.as_bytes().to_vec());
            }
            let actual = list
                .extract_mime_type()
                .map(|m| m.serialize())
                .unwrap_or_default();
            if actual != expected {
                failures.push(format!(
                    "Request/Response {values:?}: {actual:?} != {expected:?}"
                ));
            }
        }
    }
    println!(
        "content-types.json: {}/{} passed",
        total - failures.len(),
        total
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

//! WPT `fetch/data-urls/processing.any.js` and `base64.any.js`, driven through the
//! whole fetch algorithm (`fetch(input)` from a document).

mod common;

use bmux_web_fetch::{Request, Url};
use serde_json::Value;

fn run_fetch(h: &common::Harness, input: &str) -> Option<(String, Vec<u8>)> {
    let document = common::url("https://web-platform.test/fetch/data-urls/processing.html");
    let url = Url::parse_with_base(input, Some(&document)).ok()?;
    let request = Request::from_script(url, common::client(document.as_str()));
    let (response, body) = h.fetcher.fetch_bytes(request).ok()?;
    let content_type = response
        .header_list
        .get_str("content-type")
        .unwrap_or_default();
    Some((content_type, body))
}

fn bytes(value: &Value) -> Vec<u8> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|b| u8::try_from(b.as_u64().unwrap()).unwrap())
        .collect()
}

#[test]
fn data_url_processing() {
    let tests: Vec<Value> =
        serde_json::from_str(include_str!("wpt/data-urls/data-urls.json")).unwrap();
    let h = common::harness();
    let mut failures = Vec::new();
    for test in &tests {
        let input = test[0].as_str().unwrap();
        let actual = run_fetch(&h, input);
        let ok = match (&test[1], &actual) {
            (Value::Null, None) => true,
            (Value::String(mime), Some((content_type, body))) => {
                mime == content_type && bytes(&test[2]) == *body
            }
            _ => false,
        };
        if !ok {
            failures.push(format!(
                "{input:?}: expected {:?} {:?}, got {actual:?}",
                test[1],
                test.get(2)
            ));
        }
    }
    println!(
        "data-urls.json: {}/{} passed",
        tests.len() - failures.len(),
        tests.len()
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn data_url_base64() {
    let tests: Vec<Value> =
        serde_json::from_str(include_str!("wpt/data-urls/base64.json")).unwrap();
    let h = common::harness();
    let mut failures = Vec::new();
    for test in &tests {
        let input = test[0].as_str().unwrap();
        let actual = run_fetch(&h, &format!("data:;base64,{input}")).map(|(_, body)| body);
        let expected = (!test[1].is_null()).then(|| bytes(&test[1]));
        if actual != expected {
            failures.push(format!("{input:?}: expected {expected:?}, got {actual:?}"));
        }
    }
    println!(
        "base64.json: {}/{} passed",
        tests.len() - failures.len(),
        tests.len()
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

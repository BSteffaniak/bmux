//! The `JsRuntime` contract on `bmux_js`.

#![cfg(feature = "bmux_js")]

mod contract;

contract_tests!(bmux_web_api::bmux_js::BmuxJsEngine);

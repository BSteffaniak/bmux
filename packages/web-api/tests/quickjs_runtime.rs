//! The `JsRuntime` contract on `QuickJS`.

#![cfg(feature = "quickjs")]

mod contract;

contract_tests!(bmux_web_api::quickjs::QuickJsEngine);

//! Shared test harness: a loopback network, a recording host and helpers.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bmux_web_fetch::csp::Violation;
use bmux_web_fetch::host::BlobEntry;
use bmux_web_fetch::loopback::LoopbackNetwork;
use bmux_web_fetch::{BlockingFetcher, FetchClient, FetchConfig, FetchHost, Url};

/// A host with a settable clock, a blob store and a violation log.
#[derive(Debug, Default)]
pub struct TestHost {
    pub now: Mutex<u64>,
    pub blobs: Mutex<Vec<(String, BlobEntry)>>,
    pub violations: Mutex<Vec<Violation>>,
}

impl TestHost {
    pub fn advance(&self, seconds: u64) {
        *self.now.lock().unwrap() += seconds;
    }

    pub fn violations(&self) -> Vec<Violation> {
        self.violations.lock().unwrap().clone()
    }
}

impl FetchHost for TestHost {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + *self.now.lock().unwrap())
    }

    fn blob(&self, url: &Url) -> Option<BlobEntry> {
        self.blobs
            .lock()
            .unwrap()
            .iter()
            .find(|(u, _)| u == url.as_str())
            .map(|(_, e)| e.clone())
    }

    fn report_violation(&self, violation: &Violation) {
        self.violations.lock().unwrap().push(violation.clone());
    }
}

pub struct Harness {
    pub net: LoopbackNetwork,
    pub host: Arc<TestHost>,
    pub fetcher: BlockingFetcher<LoopbackNetwork>,
}

pub fn harness() -> Harness {
    harness_with(FetchConfig::default())
}

pub fn harness_with(config: FetchConfig) -> Harness {
    let net = LoopbackNetwork::new();
    let host = Arc::new(TestHost::default());
    let fetcher = BlockingFetcher::new(net.clone(), host.clone(), config);
    Harness { net, host, fetcher }
}

pub fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}

/// A top-level document client at `href`.
pub fn client(href: &str) -> FetchClient {
    FetchClient::new(url(href))
}

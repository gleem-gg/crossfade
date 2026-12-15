//! Looks for updates and downloads them, on a thread of its own: a minute
//! after the start, then every few hours, or when asked.
//!
//! The same file in Gleem Crossfade, Demilune and Desktop; keep them
//! identical.

use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use semver::Version;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use super::core::{self, Error, Fetch, Product, Store};

/// Late enough not to slow down the start.
const FIRST_CHECK: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// After a check that got no answer.
const RETRY: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Checking,
    Downloading(Version),
    /// Downloaded, checked, waiting.
    Ready(Version),
    UpToDate,
    /// Only for a check someone asked for: one in the background that fails
    /// is tried again later and nobody's problem until then.
    Failed(Error),
    /// A background check found nothing new to say.
    Quiet,
}

pub struct Service {
    wake: mpsc::Sender<()>,
}

impl Service {
    /// `notify` is called on the service's thread.
    pub fn start(
        product: Product,
        current: Version,
        user_agent: String,
        store: Arc<Store>,
        notify: impl Fn(Event) + Send + 'static,
    ) -> Self {
        let (wake, asked) = mpsc::channel();
        let run = move || {
            let http = Http::new(user_agent);
            let mut wait = FIRST_CHECK;
            loop {
                let manual = match asked.recv_timeout(wait) {
                    Ok(()) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                };
                wait = INTERVAL;
                if !manual && !store.state().automatic {
                    continue;
                }
                let result = update(&product, &current, &store, &http, manual, &notify);
                if matches!(result, Err(Error::Network(_))) {
                    wait = RETRY;
                }
                notify(match result {
                    Ok(Some(version)) => Event::Ready(version),
                    Ok(None) if manual => Event::UpToDate,
                    Err(e) if manual => Event::Failed(e),
                    Ok(None) | Err(_) => Event::Quiet,
                });
            }
        };
        if let Err(e) = std::thread::Builder::new()
            .name("updates".into())
            .spawn(run)
        {
            super::log(&format!("no update checks: {e}"));
        }
        Self { wake }
    }

    /// Look now.
    pub fn check(&self) {
        let _ = self.wake.send(());
    }
}

/// One check, and the download if there is something. The version that
/// waits to be installed afterwards.
fn update(
    product: &Product,
    current: &Version,
    store: &Store,
    http: &dyn Fetch,
    manual: bool,
    notify: &impl Fn(Event),
) -> Result<Option<Version>, Error> {
    if manual {
        notify(Event::Checking);
    }
    let nightly = store.state().nightly.unwrap_or(!current.pre.is_empty());
    let found = core::check(product, current, nightly, http)
        .inspect_err(|e| super::log(&format!("update check: {e}")))?;
    let Some(release) = found else {
        return Ok(None);
    };
    notify(Event::Downloading(release.version.clone()));
    store
        .download(product, &release, http)
        .inspect_err(|e| super::log(&format!("update {}: {e}", release.version)))?;
    Ok(Some(release.version))
}

/// Windows' own TLS (Schannel) and certificates, so nothing has to be
/// compiled in, and the machine's trust settings apply.
struct Http {
    agent: ureq::Agent,
}

impl Http {
    fn new(user_agent: String) -> Self {
        let tls = TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            // 20 MB over a bad line; the thread has nothing else to do.
            .timeout_recv_body(Some(Duration::from_secs(60 * 60)))
            .user_agent(user_agent)
            .build()
            .new_agent();
        Self { agent }
    }
}

impl Fetch for Http {
    fn get(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<Option<()>, Error> {
        let network = |e: &dyn std::fmt::Display| Error::Network(format!("{url}: {e}"));
        let mut response = self.agent.get(url).call().map_err(|e| network(&e))?;
        match response.status().as_u16() {
            200 => {}
            404 => return Ok(None),
            status => return Err(network(&format!("HTTP {status}"))),
        }
        let mut body = response.body_mut().with_config().limit(limit).reader();
        io::copy(&mut body, out).map_err(|e| network(&e))?;
        Ok(Some(()))
    }
}

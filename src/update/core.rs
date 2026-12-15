//! What an update is and which one to trust: versions, channels, the signed
//! checksum file and what is kept on disk. No windows, no processes and no
//! network of its own (see [`Fetch`]), so all of it is tested on Linux too.
//!
//! A release is `<base>/<path>/vX.Y.Z/`, with `<base>/<path>/latest` naming
//! the newest one. Neither `latest` nor the CDN is trusted: the release's
//! SHA256SUMS is signed with minisign, and the signature's trusted comment
//! names product and version, so an older signed release cannot be served as
//! a newer one, nor another product's as ours. The code-signing certificate
//! of the installer is deliberately not looked at: it changes every year or
//! so, and an update must not depend on that.
//!
//! The keys are minisign 2's post-quantum ones (SLH-DSA-SHA2-128s), and only
//! those are accepted: whoever could forge a signature could put a program
//! of theirs on every computer with the app, and a key that is built into
//! installed apps cannot be replaced in a hurry.
//!
//! This file is the same in Gleem Crossfade, Demilune and Desktop; keep them
//! identical. What differs between the apps is in `mod.rs`.

use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The app being updated, and whom it trusts.
#[derive(Debug, Clone, Copy)]
pub struct Product {
    /// Where its releases are, e.g. `https://get.gleem.gg`.
    pub base_url: &'static str,
    /// Its folder there, and the name in the signature's trusted comment.
    pub path: &'static str,
    /// The installer is `<installer>-<version><suffix>`.
    pub installer: &'static str,
    /// `-setup.exe`, or `.msi`.
    pub suffix: &'static str,
    /// The key releases are signed with (packaging/minisign2.pub).
    pub release_key: &'static str,
    /// The key CI signs nightlies with; without one there is no nightly
    /// channel. Never accepted for a release.
    pub nightly_key: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Release,
    Nightly,
}

impl Product {
    fn path(&self, channel: Channel) -> String {
        match channel {
            Channel::Release => self.path.to_owned(),
            Channel::Nightly => format!("{}/nightly", self.path),
        }
    }

    fn key(&self, channel: Channel) -> Option<&'static str> {
        match channel {
            Channel::Release => Some(self.release_key),
            Channel::Nightly => self.nightly_key,
        }
    }

    fn installer_name(&self, version: &Version) -> String {
        format!("{}-{version}{}", self.installer, self.suffix)
    }
}

/// Why there is no update to offer although there may be one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No answer, or not the expected one: try again later.
    Network(String),
    /// What arrived is not what we signed. Never installed.
    Untrusted(String),
    /// The disk.
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Network(why) => write!(f, "network: {why}"),
            Error::Untrusted(why) => write!(f, "not trusted: {why}"),
            Error::Io(why) => write!(f, "disk: {why}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

/// An HTTP GET. `Ok(None)` is a 404; every other failure is an error.
pub trait Fetch {
    /// Writes at most `limit` bytes to `out`; a longer answer is an error.
    fn get(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<Option<()>, Error>;
}

/// A checksum file is a handful of lines, a signature four.
const MAX_TEXT: u64 = 64 * 1024;
/// Our installers are 20 to 100 MB.
const MAX_INSTALLER: u64 = 512 * 1024 * 1024;

const SUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.minisig2";
const STATE: &str = "state.json";

/// A release whose signature was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub channel: Channel,
    /// The installer's file name.
    pub file: String,
    sha256: String,
    sums: String,
    signature: String,
}

impl Release {
    /// Checks the signature and reads the installer's checksum out of the
    /// signed file.
    fn verify(
        product: &Product,
        channel: Channel,
        version: Version,
        sums: String,
        signature: String,
    ) -> Result<Self, Error> {
        let untrusted = |why: String| Error::Untrusted(why);
        // A nightly never passes for a release, whoever signed it.
        if version.pre.is_empty() != (channel == Channel::Release) {
            return Err(untrusted(format!("{version} does not belong here")));
        }
        let key = product
            .key(channel)
            .ok_or_else(|| untrusted("no key for this channel".into()))?;
        // A .pub file's second line, or just that line.
        let key = key.trim().lines().last().unwrap_or_default();
        if !is_post_quantum(key) {
            return Err(untrusted("key: not an SLH-DSA key".into()));
        }
        let key = PublicKey::from_base64(key).map_err(|e| untrusted(format!("key: {e}")))?;
        let parsed = Signature::decode(&signature).map_err(|e| untrusted(e.to_string()))?;
        key.verify(sums.as_bytes(), &parsed, false)
            .map_err(|e| untrusted(e.to_string()))?;
        // Only now is the trusted comment worth reading: the signature
        // covers it.
        let expected = format!("{} v{version}", product.path(channel));
        if parsed.trusted_comment() != expected {
            return Err(untrusted(format!(
                "signed as \"{}\", expected \"{expected}\"",
                parsed.trusted_comment()
            )));
        }
        let file = product.installer_name(&version);
        let sha256 =
            checksum(&sums, &file).ok_or_else(|| untrusted(format!("{file} is not in {SUMS}")))?;
        Ok(Self {
            version,
            channel,
            file,
            sha256,
            sums,
            signature,
        })
    }
}

/// minisign keys start with their algorithm, "SL" or "Ed", which is "U0w" to
/// "U0z" or "RW" in Base64. A key only verifies signatures of its own kind.
fn is_post_quantum(key: &str) -> bool {
    key.starts_with("U0") && matches!(key.as_bytes().get(2), Some(b'w'..=b'z'))
}

/// `file`'s checksum in the output of `sha256sum`.
fn checksum(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (sum, name) = line.split_once(' ')?;
        // "<sum>  <name>", or "<sum> *<name>" for binary mode.
        let name = name.strip_prefix([' ', '*']).unwrap_or(name);
        let hex = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit());
        (name == file && hex).then(|| sum.to_ascii_lowercase())
    })
}

fn text(fetch: &dyn Fetch, url: &str) -> Result<Option<String>, Error> {
    let mut body = Vec::new();
    if fetch.get(url, MAX_TEXT, &mut body)?.is_none() {
        return Ok(None);
    }
    String::from_utf8(body)
        .map(Some)
        .map_err(|_| Error::Network(format!("{url} is not text")))
}

/// The newest release of one channel, if it is newer than `current`.
fn newest(
    product: &Product,
    channel: Channel,
    current: &Version,
    fetch: &dyn Fetch,
) -> Result<Option<Release>, Error> {
    let base = format!("{}/{}", product.base_url, product.path(channel));
    // Nothing published yet.
    let Some(latest) = text(fetch, &format!("{base}/latest"))? else {
        return Ok(None);
    };
    let latest = latest.trim();
    let version = latest
        .strip_prefix('v')
        .and_then(|v| Version::parse(v).ok())
        .ok_or_else(|| Error::Network(format!("{base}/latest names no version")))?;
    if version <= *current {
        return Ok(None);
    }
    let missing = |name: &str| Error::Network(format!("{base}/v{version}/{name} is missing"));
    let sums = text(fetch, &format!("{base}/v{version}/{SUMS}"))?.ok_or_else(|| missing(SUMS))?;
    let signature = text(fetch, &format!("{base}/v{version}/{SIGNATURE}"))?
        .ok_or_else(|| missing(SIGNATURE))?;
    Release::verify(product, channel, version, sums, signature).map(Some)
}

/// The release to update to. Whoever takes nightlies gets releases too,
/// whichever is newer; one channel failing does not hide the other.
pub fn check(
    product: &Product,
    current: &Version,
    nightly: bool,
    fetch: &dyn Fetch,
) -> Result<Option<Release>, Error> {
    let release = newest(product, Channel::Release, current, fetch);
    if !nightly || product.nightly_key.is_none() {
        return release;
    }
    let nightly = newest(product, Channel::Nightly, current, fetch);
    match (release, nightly) {
        (Ok(a), Ok(b)) => Ok(match (a, b) {
            (Some(a), Some(b)) if b.version > a.version => Some(b),
            (a, b) => a.or(b),
        }),
        (Ok(Some(found)), Err(_)) | (Err(_), Ok(Some(found))) => Ok(Some(found)),
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// What is remembered between runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Look for updates and download them without being asked.
    pub automatic: bool,
    /// Take nightlies too. Unset: if this build is one.
    pub nightly: Option<bool>,
    /// Downloaded and waiting to be installed.
    pub pending: Option<Pending>,
    /// Setup was started for this version; the next start finds out whether
    /// it worked.
    pub installing: Option<Version>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            automatic: true,
            nightly: None,
            pending: None,
            installing: None,
        }
    }
}

/// After this many tries an update is not installed by itself any more.
const MAX_ATTEMPTS: u32 = 2;

impl State {
    /// Whether the waiting update should be installed without being asked.
    pub fn due(&self) -> bool {
        self.automatic
            && self
                .pending
                .as_ref()
                .is_some_and(|p| p.attempts < MAX_ATTEMPTS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub version: Version,
    pub channel: Channel,
    /// How often installing it was tried.
    #[serde(default)]
    pub attempts: u32,
}

/// How the update started before this run went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Updated(Version),
    Failed(Version),
}

/// The updates folder: the state, and the waiting installer with the signed
/// checksum file it is checked against again before it runs.
pub struct Store {
    dir: PathBuf,
    /// Held from reading the state to writing it: the settings change on
    /// the main thread while the worker downloads.
    lock: Mutex<()>,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            lock: Mutex::new(()),
        }
    }

    /// Unreadable or missing is the default: an update is never worth
    /// failing to start for.
    pub fn state(&self) -> State {
        fs::read(self.dir.join(STATE))
            .ok()
            .and_then(|json| serde_json::from_slice(&json).ok())
            .unwrap_or_default()
    }

    /// Changes the state, unless the change changes nothing.
    pub fn update(&self, change: impl FnOnce(&mut State)) -> Result<(), Error> {
        let _lock = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let before = self.state();
        let mut state = before.clone();
        change(&mut state);
        if state == before {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_vec_pretty(&state).map_err(|e| Error::Io(e.to_string()))?;
        // Replaced in one step, so a crash leaves the old or the new one.
        let temp = self.dir.join(format!("{STATE}.new"));
        fs::write(&temp, json)?;
        fs::rename(&temp, self.dir.join(STATE))?;
        Ok(())
    }

    /// The first thing at start: how the last update went, and a clean
    /// folder once nothing waits any more.
    pub fn settle(&self, current: &Version) -> Option<Outcome> {
        let mut outcome = None;
        // If this cannot be written, the same news shows again next time.
        let _ = self.update(|state| {
            outcome = state.installing.take().map(|version| {
                if *current >= version {
                    Outcome::Updated(version)
                } else {
                    Outcome::Failed(version)
                }
            });
            if state
                .pending
                .as_ref()
                .is_some_and(|p| p.version <= *current)
            {
                state.pending = None;
            }
        });
        if self.state().pending.is_none() {
            self.clean();
        }
        outcome
    }

    /// Removes every file but the state.
    fn clean(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name() != STATE && entry.file_type().is_ok_and(|t| t.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// The waiting update, checked as if it had just arrived.
    pub fn pending(&self, product: &Product) -> Result<Option<(Release, PathBuf)>, Error> {
        let Some(pending) = self.state().pending else {
            return Ok(None);
        };
        let release = Release::verify(
            product,
            pending.channel,
            pending.version,
            fs::read_to_string(self.dir.join(SUMS))?,
            fs::read_to_string(self.dir.join(SIGNATURE))?,
        )?;
        let path = self.dir.join(&release.file);
        Ok(Some((release, path)))
    }

    /// Reads the installer once more through `file`, which the caller keeps
    /// open until setup runs from it.
    pub fn check_installer(release: &Release, file: &mut dyn Read) -> Result<(), Error> {
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        loop {
            match file.read(&mut buffer)? {
                0 => break,
                n => hash.update(&buffer[..n]),
            }
        }
        matches(release, &hex(&hash.finalize()))
    }

    /// Downloads the installer, checks it and makes it the waiting update.
    pub fn download(
        &self,
        product: &Product,
        release: &Release,
        fetch: &dyn Fetch,
    ) -> Result<(), Error> {
        let waits = self
            .state()
            .pending
            .as_ref()
            .is_some_and(|p| p.version == release.version && p.channel == release.channel);
        if waits && matches!(self.pending(product), Ok(Some((_, path))) if path.is_file()) {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        // The old one goes first, so the state never names a mixture.
        self.update(|state| state.pending = None)?;
        self.clean();

        let part = self.dir.join(format!("{}.part", release.file));
        let mut out = Hashing {
            file: fs::File::create(&part)?,
            hash: Sha256::new(),
        };
        let url = format!(
            "{}/{}/v{}/{}",
            product.base_url,
            product.path(release.channel),
            release.version,
            release.file
        );
        let fetched = fetch
            .get(&url, MAX_INSTALLER, &mut out)
            .and_then(|found| found.ok_or_else(|| Error::Network(format!("{url} is missing"))))
            .and_then(|()| out.file.sync_all().map_err(Error::from))
            .and_then(|()| matches(release, &hex(&out.hash.clone().finalize())));
        drop(out);
        if let Err(e) = fetched {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        fs::rename(&part, self.dir.join(&release.file))?;
        fs::write(self.dir.join(SUMS), &release.sums)?;
        fs::write(self.dir.join(SIGNATURE), &release.signature)?;
        self.update(|state| {
            state.pending = Some(Pending {
                version: release.version.clone(),
                channel: release.channel,
                attempts: 0,
            });
        })
    }

    /// Turns nightlies on or off; off also drops one that waits.
    pub fn set_nightly(&self, on: bool) -> Result<(), Error> {
        self.update(|state| {
            state.nightly = Some(on);
            if !on
                && state
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.channel == Channel::Nightly)
            {
                state.pending = None;
            }
        })
    }

    /// Setup is about to start for the waiting update.
    pub fn begin(&self) -> Result<(), Error> {
        self.update(|state| {
            if let Some(pending) = &mut state.pending {
                pending.attempts += 1;
                state.installing = Some(pending.version.clone());
            }
        })
    }

    /// Setup ended and this app still runs: nothing was installed.
    pub fn abort(&self) -> Result<(), Error> {
        self.update(|state| state.installing = None)
    }
}

fn matches(release: &Release, sha256: &str) -> Result<(), Error> {
    if sha256 == release.sha256 {
        Ok(())
    } else {
        Err(Error::Untrusted(format!(
            "{} does not have the signed checksum",
            release.file
        )))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Hashing {
    file: fs::File,
    hash: Sha256,
}

impl Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

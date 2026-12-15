//! The updater against a made-up server and throwaway keys.

use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::sync::{Mutex, OnceLock};

use minisign::{KeyAlgorithm, KeyPair};
use semver::Version;
use sha2::{Digest, Sha256};

use super::core::*;

const INSTALLER: &[u8] = b"MZ the new version";

struct Keys {
    release: KeyPair,
    nightly: KeyPair,
    product: Product,
}

/// Product keys are `'static` (they are built in), hence the leaks.
fn keys() -> &'static Keys {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    KEYS.get_or_init(|| {
        let release = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::SlhDsa).unwrap();
        let nightly = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::SlhDsa).unwrap();
        let leak = |pair: &KeyPair| &*pair.pk.to_base64().leak();
        let product = Product {
            base_url: "https://get.example",
            path: "app",
            installer: "App",
            suffix: "-setup.exe",
            release_key: leak(&release),
            nightly_key: Some(leak(&nightly)),
        };
        Keys {
            release,
            nightly,
            product,
        }
    })
}

fn v(version: &str) -> Version {
    Version::parse(version).unwrap()
}

/// Signing takes a second or so, and most tests sign the same few things.
fn sign(key: &KeyPair, text: &str, comment: &str) -> String {
    type Made = HashMap<(String, String, String), String>;
    static MADE: OnceLock<Mutex<Made>> = OnceLock::new();
    let id = (key.pk.to_base64(), text.to_owned(), comment.to_owned());
    let mut made = MADE.get_or_init(Mutex::default).lock().unwrap();
    made.entry(id)
        .or_insert_with(|| {
            minisign::sign(
                Some(&key.pk),
                &key.sk,
                Cursor::new(text.as_bytes()),
                Some(comment),
                None,
            )
            .unwrap()
            .into_string()
        })
        .clone()
}

#[derive(Default)]
struct Server {
    files: HashMap<String, Vec<u8>>,
    /// URLs containing this get no answer.
    down: Option<&'static str>,
}

impl Server {
    fn put(&mut self, path: &str, body: impl Into<Vec<u8>>) {
        self.files
            .insert(format!("https://get.example/{path}"), body.into());
    }

    /// Publishes a version as packaging/windows/release.sh does.
    fn publish(&mut self, path: &str, version: &str, key: &KeyPair, comment: &str) {
        let file = format!("App-{version}-setup.exe");
        let sum: String = Sha256::digest(INSTALLER)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sums = format!("{}  other.msi\n{sum}  {file}\n", "0".repeat(64));
        let signature = sign(key, &sums, comment);
        self.put(&format!("{path}/v{version}/SHA256SUMS"), sums);
        self.put(&format!("{path}/v{version}/SHA256SUMS.minisig2"), signature);
        self.put(&format!("{path}/v{version}/{file}"), INSTALLER);
        self.put(&format!("{path}/latest"), format!("v{version}\n"));
    }

    fn release(version: &str) -> Self {
        let mut server = Self::default();
        server.add_release(version);
        server
    }

    fn add_release(&mut self, version: &str) {
        let comment = format!("app v{version}");
        self.publish("app", version, &keys().release, &comment);
    }

    fn add_nightly(&mut self, version: &str) {
        let comment = format!("app/nightly v{version}");
        self.publish("app/nightly", version, &keys().nightly, &comment);
    }

    fn check(&self, current: &str, nightly: bool) -> Result<Option<String>, Error> {
        check(&keys().product, &v(current), nightly, self)
            .map(|found| found.map(|release| release.version.to_string()))
    }
}

impl Fetch for Server {
    fn get(&self, url: &str, limit: u64, out: &mut dyn Write) -> Result<Option<()>, Error> {
        if self.down.is_some_and(|down| url.contains(down)) {
            return Err(Error::Network("down".into()));
        }
        let Some(body) = self.files.get(url) else {
            return Ok(None);
        };
        assert!(body.len() as u64 <= limit);
        out.write_all(body)?;
        Ok(Some(()))
    }
}

fn found(version: &str) -> Result<Option<String>, Error> {
    Ok(Some(version.to_owned()))
}

fn untrusted(result: Result<Option<String>, Error>) -> bool {
    matches!(result, Err(Error::Untrusted(_)))
}

#[test]
fn offers_only_newer_releases() {
    let server = Server::release("0.2.0");
    assert_eq!(server.check("0.1.0", false), found("0.2.0"));
    assert_eq!(server.check("0.2.0", false), Ok(None));
    assert_eq!(server.check("0.3.0", false), Ok(None));
    assert_eq!(
        Server::release("0.10.0").check("0.9.0", false),
        found("0.10.0")
    );
}

#[test]
fn nothing_published_is_no_error() {
    assert_eq!(Server::default().check("0.1.0", false), Ok(None));
    assert_eq!(Server::default().check("0.1.0", true), Ok(None));
}

#[test]
fn nightlies_are_for_those_who_want_them() {
    let mut server = Server::release("0.2.0");
    server.add_nightly("0.2.1-nightly.20261215.7.gabc1234");
    assert_eq!(server.check("0.1.0", false), found("0.2.0"));
    assert_eq!(
        server.check("0.1.0", true),
        found("0.2.1-nightly.20261215.7.gabc1234")
    );
}

/// The nightly workflow names them after the *next* patch: newer than the
/// release they follow, older than the one they lead to.
#[test]
fn nightlies_sort_between_the_releases() {
    let mut server = Server::release("0.2.0");
    let nightly = "0.2.1-nightly.20261215.7.gabc1234";
    server.add_nightly(nightly);
    assert_eq!(server.check(nightly, true), Ok(None));
    // Not back to the release it is based on, either.
    assert_eq!(server.check(nightly, false), Ok(None));
    // A second one on the same day, and one whose commit sorts lower.
    for next in [
        "0.2.1-nightly.20261215.10.g0000000",
        "0.2.1-nightly.20261216.11.g0000000",
    ] {
        server.add_nightly(next);
        assert_eq!(server.check(nightly, true), found(next));
    }
    for release in ["0.2.1", "0.3.0"] {
        server.add_release(release);
        assert_eq!(server.check(nightly, true), found(release));
        assert_eq!(server.check(nightly, false), found(release));
    }
}

#[test]
fn one_channel_down_does_not_hide_the_other() {
    let mut server = Server::release("0.2.0");
    server.add_nightly("0.2.1-nightly.20261215.7.gabc1234");
    server.down = Some("/nightly/");
    assert_eq!(server.check("0.1.0", true), found("0.2.0"));
    assert!(server.check("0.2.0", true).is_err());
}

#[test]
fn another_key_is_not_trusted() {
    let mut server = Server::default();
    server.publish("app", "0.2.0", &keys().nightly, "app v0.2.0");
    assert!(untrusted(server.check("0.1.0", false)));
    // The release key does not sign nightlies either.
    let mut server = Server::default();
    let version = "0.2.1-nightly.20261215.7.gabc1234";
    server.publish(
        "app/nightly",
        version,
        &keys().release,
        &format!("app/nightly v{version}"),
    );
    assert!(untrusted(server.check("0.1.0", true)));
}

#[test]
fn a_signature_is_for_one_product_version_and_channel() {
    for comment in ["other v0.2.0", "app v0.1.0", "app/nightly v0.2.0", ""] {
        let mut server = Server::default();
        server.publish("app", "0.2.0", &keys().release, comment);
        assert!(untrusted(server.check("0.1.0", false)), "{comment}");
    }
}

/// An old, properly signed release under a new version's name.
#[test]
fn an_old_release_cannot_pose_as_a_new_one() {
    let mut server = Server::release("0.1.5");
    for file in ["SHA256SUMS", "SHA256SUMS.minisig2"] {
        let old = server.files[&format!("https://get.example/app/v0.1.5/{file}")].clone();
        server.put(&format!("app/v0.9.0/{file}"), old);
    }
    server.put("app/latest", "v0.9.0\n");
    assert!(untrusted(server.check("0.2.0", false)));
}

#[test]
fn the_release_channel_takes_no_nightly() {
    let mut server = Server::default();
    let version = "0.3.0-nightly.20261215.7.gabc1234";
    server.publish("app", version, &keys().release, &format!("app v{version}"));
    assert!(untrusted(server.check("0.2.0", false)));
}

#[test]
fn changed_checksums_are_not_trusted() {
    let mut server = Server::release("0.2.0");
    let url = "https://get.example/app/v0.2.0/SHA256SUMS";
    server.files.get_mut(url).unwrap()[0] = b'1';
    assert!(untrusted(server.check("0.1.0", false)));
}

#[test]
fn nonsense_in_latest_is_a_failed_check() {
    for latest in ["", "0.2.0", "v", "<html>"] {
        let mut server = Server::release("0.2.0");
        server.put("app/latest", latest);
        assert!(matches!(
            server.check("0.1.0", false),
            Err(Error::Network(_))
        ));
    }
}

// --- What is on disk --------------------------------------------------------

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    server: Server,
}

impl Fixture {
    fn new(server: Server) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("updates"));
        Self { dir, store, server }
    }

    fn download(&self, current: &str) -> Result<(), Error> {
        let release = check(&keys().product, &v(current), true, &self.server)?.unwrap();
        self.store.download(&keys().product, &release, &self.server)
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("updates"))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn pending_version(&self) -> Option<String> {
        self.store.state().pending.map(|p| p.version.to_string())
    }
}

#[test]
fn a_download_waits_and_is_checked_again() {
    let f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    assert_eq!(
        f.files(),
        [
            "App-0.2.0-setup.exe",
            "SHA256SUMS",
            "SHA256SUMS.minisig2",
            "state.json"
        ]
    );
    let (release, path) = f.store.pending(&keys().product).unwrap().unwrap();
    assert_eq!(release.version, v("0.2.0"));
    let mut file = std::fs::File::open(&path).unwrap();
    Store::check_installer(&release, &mut file).unwrap();

    // Swapped on disk, between the download and the install.
    std::fs::write(&path, b"MZ something else").unwrap();
    let mut file = std::fs::File::open(&path).unwrap();
    assert!(matches!(
        Store::check_installer(&release, &mut file),
        Err(Error::Untrusted(_))
    ));
}

#[test]
fn a_damaged_download_leaves_nothing_behind() {
    let mut server = Server::release("0.2.0");
    server.put("app/v0.2.0/App-0.2.0-setup.exe", b"MZ damaged".to_vec());
    let f = Fixture::new(server);
    assert!(matches!(f.download("0.1.0"), Err(Error::Untrusted(_))));
    assert_eq!(f.pending_version(), None);
    assert!(!f.files().iter().any(|name| name.starts_with("App-")));
}

#[test]
fn an_interrupted_download_is_tried_again() {
    let mut f = Fixture::new(Server::release("0.2.0"));
    f.server.down = Some("setup.exe");
    assert!(matches!(f.download("0.1.0"), Err(Error::Network(_))));
    assert_eq!(f.pending_version(), None);
    f.server.down = None;
    f.download("0.1.0").unwrap();
    assert_eq!(f.pending_version().as_deref(), Some("0.2.0"));
}

#[test]
fn what_waits_is_not_downloaded_twice() {
    let mut f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    f.server.down = Some("setup.exe");
    f.download("0.1.0").unwrap();
}

#[test]
fn a_newer_version_replaces_the_waiting_one() {
    let mut f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    f.server.add_release("0.3.0");
    f.download("0.1.0").unwrap();
    assert_eq!(f.pending_version().as_deref(), Some("0.3.0"));
    assert!(!f.files().contains(&"App-0.2.0-setup.exe".to_owned()));
}

#[test]
fn the_next_start_knows_how_it_went() {
    let f = Fixture::new(Server::release("0.2.0"));
    assert_eq!(f.store.settle(&v("0.1.0")), None);
    f.download("0.1.0").unwrap();
    f.store.begin().unwrap();
    // Still the old version: it waits for another try.
    assert_eq!(
        f.store.settle(&v("0.1.0")),
        Some(Outcome::Failed(v("0.2.0")))
    );
    assert_eq!(f.store.state().pending.unwrap().attempts, 1);
    assert_eq!(f.store.settle(&v("0.1.0")), None);

    f.store.begin().unwrap();
    assert_eq!(
        f.store.settle(&v("0.2.0")),
        Some(Outcome::Updated(v("0.2.0")))
    );
    assert_eq!(f.files(), ["state.json"]);
    assert_eq!(f.store.settle(&v("0.2.0")), None);
}

/// The installer starts the old version again when it fails, which would
/// start the installer again, and so on.
#[test]
fn an_update_that_keeps_failing_waits_for_a_click() {
    let f = Fixture::new(Server::release("0.2.0"));
    assert!(!f.store.state().due());
    f.download("0.1.0").unwrap();
    for _ in 0..2 {
        assert!(f.store.state().due());
        f.store.begin().unwrap();
        f.store.settle(&v("0.1.0"));
    }
    assert!(!f.store.state().due());
    assert_eq!(f.pending_version().as_deref(), Some("0.2.0"));
    // The same one found again is the same one; the next one starts over.
    f.download("0.1.0").unwrap();
    assert!(!f.store.state().due());
}

#[test]
fn nothing_installs_itself_with_automatic_updates_off() {
    let f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    f.store.update(|state| state.automatic = false).unwrap();
    assert!(!f.store.state().due());
}

#[test]
fn a_declined_install_still_waits() {
    let f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    f.store.begin().unwrap();
    f.store.abort().unwrap();
    assert_eq!(f.store.settle(&v("0.1.0")), None);
    assert_eq!(f.pending_version().as_deref(), Some("0.2.0"));
}

#[test]
fn leaving_the_nightlies_drops_a_waiting_one() {
    let mut server = Server::default();
    server.add_nightly("0.2.1-nightly.20261215.7.gabc1234");
    let f = Fixture::new(server);
    f.download("0.1.0").unwrap();
    f.store.set_nightly(false).unwrap();
    assert_eq!(f.pending_version(), None);
    assert_eq!(f.store.state().nightly, Some(false));

    let f = Fixture::new(Server::release("0.2.0"));
    f.download("0.1.0").unwrap();
    f.store.set_nightly(false).unwrap();
    assert_eq!(f.pending_version().as_deref(), Some("0.2.0"));
}

#[test]
fn a_broken_state_file_is_a_fresh_start() {
    let f = Fixture::new(Server::default());
    std::fs::create_dir_all(f.dir.path().join("updates")).unwrap();
    for broken in ["", "{", "{\"pending\": 3}"] {
        std::fs::write(f.dir.path().join("updates/state.json"), broken).unwrap();
        assert_eq!(f.store.state(), State::default());
    }
    assert!(f.store.state().automatic);
}

/// Ed25519 is not enough, even with a key that was built in by mistake.
#[test]
fn only_post_quantum_keys_are_trusted() {
    let old = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap();
    let product = Product {
        release_key: old.pk.to_base64().leak(),
        ..keys().product
    };
    let mut server = Server::default();
    server.publish("app", "0.2.0", &old, "app v0.2.0");
    for product in [&product, &keys().product] {
        let result = check(product, &v("0.1.0"), false, &server);
        assert!(matches!(result, Err(Error::Untrusted(_))));
    }
}

#[test]
fn a_build_without_a_key_trusts_nothing() {
    let product = Product {
        release_key: "",
        ..keys().product
    };
    let result = check(&product, &v("0.1.0"), false, &Server::release("0.2.0"));
    assert!(matches!(result, Err(Error::Untrusted(_))));
}

/// The keys in packaging/, once they are there, as build-installer.ps1
/// passes them in.
#[test]
fn the_keys_in_the_repository_are_usable() {
    // The crate is the repository in one app and a folder in it in the other.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let packaging = [root.join("packaging"), root.join("../packaging")]
        .into_iter()
        .find(|dir| dir.is_dir())
        .unwrap();
    for name in ["minisign2.pub", "minisign2-nightly.pub"] {
        let Ok(key) = std::fs::read_to_string(packaging.join(name)) else {
            continue;
        };
        let product = Product {
            release_key: key.leak(),
            ..keys().product
        };
        // Signed by a throwaway key: refused for that, not for the key.
        match check(&product, &v("0.1.0"), false, &Server::release("0.2.0")) {
            Err(Error::Untrusted(why)) => assert!(!why.starts_with("key"), "{name}: {why}"),
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn the_old_folder_moves_into_the_apps() {
    let data = tempfile::tempdir().unwrap();
    let (new, old) = (
        data.path().join(super::DIR),
        data.path().join(super::OLD_DIR),
    );

    // A new user.
    assert_eq!(super::folder(data.path()), new.join("updates"));
    assert!(!new.exists());

    // The app's folder has to come first.
    std::fs::create_dir_all(old.join("updates")).unwrap();
    std::fs::write(old.join("updates/state.json"), "{}").unwrap();
    assert_eq!(super::folder(data.path()), old.join("updates"));
    assert!(!new.exists());

    std::fs::create_dir(&new).unwrap();
    assert_eq!(super::folder(data.path()), new.join("updates"));
    assert!(new.join("updates/state.json").exists());
    assert!(!old.exists());

    // Moved once; what is there now wins.
    std::fs::create_dir_all(old.join("updates")).unwrap();
    assert_eq!(super::folder(data.path()), new.join("updates"));
    assert!(new.join("updates/state.json").exists());
}

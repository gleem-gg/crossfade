# Windows: installer, releases and updates

| File | What it does |
|---|---|
| `build-installer.ps1` | Builds the app and its installer, on Windows |
| `notices.ps1` | Adds the licenses of the libraries and crates in the installer; `licenses\` has those the GTK bundle lacks |
| `crossfade.iss` | The installer (Inno Setup) |
| `release.sh` | Signs and publishes a release, on the computer with the update key |
| `release.conf` | What `release.sh` needs to know about this app |
| `../publish.sh` | Uploads to get.gleem.gg |

## How an update reaches a user

Windows has no package manager that would bring them, so the app looks itself
(`src/update`): one minute after the start, then every six hours.

```
https://get.gleem.gg/crossfade/latest                 v1.2.3
https://get.gleem.gg/crossfade/v1.2.3/SHA256SUMS
https://get.gleem.gg/crossfade/v1.2.3/SHA256SUMS.minisig2
https://get.gleem.gg/crossfade/v1.2.3/GleemCrossfade-1.2.3-setup.exe
https://get.gleem.gg/crossfade/nightly/…              the same, for nightly builds
```

It downloads a newer version in the background and installs it when the user
clicks "Restart to Update", never by itself: setup needs an administrator for
the driver.

What it checks is the minisign signature of `SHA256SUMS`, not the code-signing
certificate. That certificate can be replaced by any other without installed
apps noticing.

## Keys

| | Made with | Where the secret half is |
|---|---|---|
| Releases, `packaging/minisign2.pub` | `rsign generate` | `~/.minisign/gleem-releases2.key`, with a password. Never in CI |
| Nightly builds, `packaging/minisign2-nightly.pub` | `rsign generate --unencrypted` | The secret `MINISIGN2_NIGHTLY_KEY` of this repository |

Both are post-quantum keys (SLH-DSA-SHA2-128s); the app accepts no others.
minisign can read them from version 2.0.0. `rsign` is `cargo install rsign2`.

**Losing the release key means that no installed app can ever be updated
again.** Keep the file and its password offline in a second place, and try once
whether they can be restored from there.

Without `minisign2.pub` the build works, but the app never updates itself and
offers no updates.

## Releasing

1. Set the version in `Cargo.toml`, commit, and push a signed tag:
   `git tag -s v1.2.3 -m v1.2.3 && git push origin v1.2.3`
2. `gh release create v1.2.3 --verify-tag --generate-notes`
3. `DRY_RUN=1 packaging/windows/release.sh v1.2.3` signs and checks everything
   without uploading. Try `build/release/*-setup.exe` on Windows.
4. `packaging/windows/release.sh v1.2.3`

The card signs the installer, not the driver: that stays test-signed until
Microsoft has signed it (driver/README.md). Once it has, build with
`-DriverPackage`.

A published version is never replaced. If something is wrong with it, release
the next one.

**Code signing** is on (`CODE_SIGNING` in `release.conf`). With `no`, releases need
no card, and Windows warns about an unknown publisher when the installer is
opened. It can change with any release.

**A new certificate or card:** change the block at the top of `release.sh` and
the intermediate certificate next to it, in all apps that have this script.

## Trying updates

The server and the key can be built in for a test:

```powershell
$env:GLEEM_UPDATE_URL = 'http://127.0.0.1:8000'
$env:GLEEM_UPDATE_KEY = '<second line of a throwaway .pub>'
.\packaging\windows\build-installer.ps1 -GtkRoot C:\gtk -Version 0.1.0
```

Install that, then build a newer `-Version`, put it into the folders above with
a `SHA256SUMS` signed by the throwaway key, and serve them with
`python -m http.server`. The signature's trusted comment has to be
`crossfade v<version>`. `-Release` refuses both variables.

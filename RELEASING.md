# Releasing Crossfade

Replace `0.13.0` with the new version everywhere below. Run the commands from
the repository root unless a step says otherwise.

| Step | What it reaches |
|---|---|
| Merge the version bump into `main` | Fedora (COPR builds every push to `main`) |
| Publish the GitHub release | Discord and the AUR, through `release.yml` |
| Run `packaging/windows/release.sh` | Every Windows user, through the updater |
| Update the Flathub manifest | Flathub |

**A published version is never replaced.** If something is wrong, release the
next one.

## 1. Bump the version

```sh
git switch main && git pull
git switch -c release/0.13.0
```

Change the version in:

- [ ] `Cargo.toml`, then run `cargo check` to update `Cargo.lock`
- [ ] `packaging/gleem-crossfade.spec`: `Version:` and a new `%changelog` entry
- [ ] `packaging/flatpak/gg.gleem.Crossfade.metainfo.xml`: a new `<release>` on
      top, with version, date and notes. If the screenshots changed, point their
      URLs at the new tag
- [ ] `driver/CrossfadeAudio.inf`: `DriverVer`
- [ ] `driver/CrossfadeAudio.vcxproj`: `CfDriverVersion` and the comment above it
- [ ] `driver/README.md`: the `DriverVer` example

Leave `packaging/aur` alone: the release workflow sets its version.

This finds version strings you missed. Hits in old changelog entries are fine:

```sh
git grep -n '0\.12\.' -- . ':!Cargo.lock' ':!packaging/flatpak/cargo-sources.json'
```

## 2. Regenerate cargo-sources.json

Flathub builds offline, so this file has to match `Cargo.lock`. Get the
generator once:

```sh
curl -fLo ~/.local/bin/flatpak-cargo-generator.py \
  https://raw.githubusercontent.com/flatpak/flatpak-builder-tools/master/cargo/flatpak-cargo-generator.py
```

```sh
uv run ~/.local/bin/flatpak-cargo-generator.py Cargo.lock \
  -o packaging/flatpak/cargo-sources.json
```

No change means that no dependency changed.

## 3. Check and merge

```sh
make check
appstreamcli validate packaging/flatpak/gg.gleem.Crossfade.metainfo.xml
git diff
git commit -am "Bump version to 0.13.0"
git push -u origin release/0.13.0
gh pr create --fill
gh pr checks --watch
```

Merge the pull request when CI is green. This starts the COPR build.

## 4. Tag

```sh
git switch main && git pull
grep -m1 '^version' Cargo.toml    # has to be the new version
git tag -s v0.13.0 -m "Gleem Crossfade v0.13.0"
git push origin v0.13.0
```

The tag has to be signed, or `release.sh` refuses it. Pushing it builds the
unsigned Windows installer.

## 5. Publish the GitHub release

Write the notes to a file first: they are posted to Discord as they are, and
editing the release later does not change that post.

```sh
gh release create v0.13.0 --verify-tag \
  --title "Gleem Crossfade v0.13.0" --notes-file notes.md
gh run watch "$(gh run list -w release.yml -L 1 --json databaseId -q '.[0].databaseId')"
```

The workflow attaches the vendor tarball, posts to Discord and updates the AUR.

## 6. Publish for Windows

Needs the code-signing card in its reader and its PIN, the update key in
`~/.minisign/gleem-releases2.key` and its password, and `~/.bunny-api-key`.

```sh
DRY_RUN=1 packaging/windows/release.sh v0.13.0    # signs, uploads nothing
```

Try `packaging/windows/build/release/*-setup.exe` on Windows, then:

```sh
packaging/windows/release.sh v0.13.0
```

It asks before it publishes to every user. Details:
[packaging/windows/README.md](packaging/windows/README.md).

## 7. Update Flathub

Until the app is accepted, work in the submission's branch
(`crossfade-submission` in `gleem-gg/flathub`). Afterwards, open a pull request
in the app's own repository under `github.com/flathub`.

**Do this step by hand.** Flathub allows no AI-generated or AI-assisted content
in manifests, nor in pull request descriptions, commit messages and replies. See
its [Generative AI policy](https://docs.flathub.org/docs/for-app-authors/requirements#generative-ai-policy).

1. In `gg.gleem.Crossfade.yml`, set the source's `tag`, and its `commit` to what
   this prints:

   ```sh
   git rev-parse 'v0.13.0^{commit}'
   ```

2. From the Flathub repository, copy the crate list of the tag:

   ```sh
   git -C ../crossfade show v0.13.0:packaging/flatpak/cargo-sources.json > cargo-sources.json
   ```

3. Lint, build and install it, then try the app:

   ```sh
   flatpak run --command=flatpak-builder-lint org.flatpak.Builder manifest gg.gleem.Crossfade.yml
   flatpak run --command=flathub-build org.flatpak.Builder --install gg.gleem.Crossfade.yml
   flatpak run gg.gleem.Crossfade
   ```

4. Commit only the manifest and `cargo-sources.json`, not the build folders, and
   push. In the submission pull request, comment `bot, build`.

Also update the copy of the manifest in `packaging/flatpak/` here.

## 8. Check that it arrived

- [ ] [GitHub release](https://github.com/gleem-gg/crossfade/releases/latest)
      has the vendor tarball and the Windows installer
- [ ] `curl https://get.gleem.gg/crossfade/latest` prints the new version
- [ ] [AUR](https://aur.archlinux.org/packages/gleem-crossfade) and
      [COPR](https://copr.fedorainfracloud.org/coprs/gleem/crossfade/) have it
- [ ] The Discord announcement is there

#!/usr/bin/env bash
#
# Signs and publishes a Windows release. Run on the computer with the update
# key and the code-signing card, after pushing the signed tag and creating its
# GitHub release:
#
#   packaging/windows/release.sh v1.2.3
#
# 1. waits for the tag's "Windows release" run and downloads its installers,
#    which are not signed yet;
# 2. signs them with the key on the card (Authenticode, timestamped, so they
#    stay valid after the certificate expired). Not with CODE_SIGNING=no in
#    release.conf: then there is no card, and Windows warns about an unknown
#    publisher when the installer is opened;
# 3. signs their checksums with the update key. This, not the certificate, is
#    what the installed apps check, so the certificate can be replaced by any
#    other at any time;
# 4. uploads everything to https://get.gleem.gg/<product>/v1.2.3/, then
#    points `latest` at it, which updates every user, and attaches the
#    installers to the GitHub release.
#
# The same script in Gleem Crossfade, Demilune and Desktop; keep them
# identical. release.conf has what differs.
#
# Needs git, gh, jq, curl and rsign (cargo install rsign2); for code signing
# also openssl, pkcs11-tool (opensc) and osslsigncode.
#
#   DRY_RUN=1       sign and check everything, upload nothing; the files end
#                   up in packaging/windows/build/release
#   UPDATE_KEY      the update key's secret half
#   BUNNY_STORAGE_PASSWORD  fetched with ~/.bunny-api-key if unset
set -euo pipefail

# ---- The code-signing certificate ---------------------------------------------
# Everything to change when there is a new card or certificate. Apps that are
# already installed do not care.
#
# The Certum card in the ACR40T reader, profile "standard": "Open Source
# Developer René Preuß", valid until 2027-03-11.
CARD_MODULE="${CARD_MODULE:-$(ls /opt/proCertumCardManager/sc30pkcs11-*.so 2>/dev/null | sort -V | tail -n1)}"
CARD_TOKEN="${CARD_TOKEN:-profil standardowy}"
CARD_KEY_ID="${CARD_KEY_ID:-f0a5f7cf02392739f9769983ecc648ae348265bc}"
# Embedded in the signature, so Windows can build the chain without fetching
# it: Certum Code Signing 2021 CA, issued by Certum Trusted Network CA 2.
INTERMEDIATE="${INTERMEDIATE:-certum-code-signing-2021-ca.pem}"
TIMESTAMP_URL="${TIMESTAMP_URL:-http://time.certum.pl}"
# --------------------------------------------------------------------------------

UPDATE_KEY="${UPDATE_KEY:-$HOME/.minisign/gleem-releases2.key}"
WORKFLOW=windows-release.yml

die() { echo "release: $*" >&2; exit 1; }
say() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
cd "$root"
# shellcheck source=/dev/null
. "$here/release.conf"
case "${CODE_SIGNING:-}" in yes|no) ;; *) die "CODE_SIGNING in release.conf has to be yes or no" ;; esac

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: $0 v1.2.3"
version="${tag#v}"
pub="$root/packaging/minisign2.pub"

# ---- Before anything takes long ------------------------------------------------
tools=(git gh jq curl rsign sha256sum)
[ "$CODE_SIGNING" = no ] || tools+=(openssl pkcs11-tool osslsigncode)
for tool in "${tools[@]}"; do
    command -v "$tool" >/dev/null || die "$tool is not installed"
done
[ -r "$pub" ] || die "$pub is missing; see packaging/windows/README.md"
[ -r "$UPDATE_KEY" ] || die "the update key $UPDATE_KEY is missing"
if [ "$CODE_SIGNING" = yes ]; then
    [ -r "$CARD_MODULE" ] || die "the card's PKCS#11 library is missing (CARD_MODULE)"
    [[ "$INTERMEDIATE" == /* ]] || INTERMEDIATE="$here/$INTERMEDIATE"
    [ -r "$INTERMEDIATE" ] || die "$INTERMEDIATE is missing"
    CA_BUNDLE="${CA_BUNDLE:-}"
    for f in /etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem /etc/ssl/certs/ca-certificates.crt; do
        [ -z "$CA_BUNDLE" ] && [ -r "$f" ] && CA_BUNDLE="$f"
    done
    [ -r "$CA_BUNDLE" ] || die "set CA_BUNDLE to the system's root certificates"
fi

git fetch -q origin "refs/tags/$tag:refs/tags/$tag" || die "no tag $tag on GitHub, or another one here"
git verify-tag "$tag" 2>/dev/null || die "$tag is not a signed tag that verifies"
commit="$(git rev-parse "$tag^{commit}")"
found="$(version_of_the_tag "$tag")"
[ "$found" = "$version" ] || die "$tag, but the version in the code is $found"
[ "$(git show "$tag:packaging/minisign2.pub" 2>/dev/null)" = "$(cat "$pub")" ] ||
    die "$tag was built for another update key than packaging/minisign2.pub"
gh release view "$tag" -R "$REPO" >/dev/null 2>&1 ||
    die "create the GitHub release first: gh release create $tag -R $REPO --verify-tag"

live="$(curl -fsS "https://get.gleem.gg/$PRODUCT/latest" 2>/dev/null || true)"
if [ -n "$live" ]; then
    newest="$(printf '%s\n' "$live" "$tag" | sort -V | tail -n1)"
    [ "$newest" = "$tag" ] && [ "$live" != "$tag" ] || die "$live is already published"
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

if [ "$CODE_SIGNING" = yes ]; then
    pkcs11-tool --module "$CARD_MODULE" --token-label "$CARD_TOKEN" --read-object \
        --type cert --id "$CARD_KEY_ID" -o "$work/cert.der" >/dev/null 2>&1 ||
        die "no certificate on the card; is it in the reader?"
    certificate="$(openssl x509 -inform DER -in "$work/cert.der" -noout -subject -enddate -nameopt multiline,utf8,-esc_msb)"
    say "Code-signing certificate"
    sed -n 's/^ *commonName *= */    /p; s/^notAfter=/    valid until /p' <<<"$certificate"
    openssl x509 -inform DER -in "$work/cert.der" -noout -checkend 0 >/dev/null ||
        die "the certificate has expired"
    openssl x509 -inform DER -in "$work/cert.der" -noout -checkend $((60 * 24 * 3600)) >/dev/null ||
        printf '\033[1;33m    It expires in less than 60 days: order the next one.\033[0m\n'
else
    printf '\033[1;33m==> Not code-signed (CODE_SIGNING=no in release.conf): Windows will warn about an unknown publisher.\033[0m\n'
fi

# ---- The unsigned installers ---------------------------------------------------
say "Waiting for the build of $tag ($commit)"
run=""
for _ in $(seq 30); do
    run="$(gh run list -R "$REPO" -w "$WORKFLOW" --commit "$commit" --event push -L 20 \
        --json databaseId,headBranch -q "[.[] | select(.headBranch == \"$tag\")][0].databaseId // empty")"
    [ -n "$run" ] && break
    sleep 10
done
[ -n "$run" ] || die "no \"Windows release\" run for $tag"
gh run watch "$run" -R "$REPO" --exit-status >/dev/null || die "the build failed: gh run view $run -R $REPO"
gh run download "$run" -R "$REPO" -n windows -D "$work/unsigned"

# ---- Signing -------------------------------------------------------------------
pkcs11="pkcs11:token=$(jq -rn --arg t "$CARD_TOKEN" '$t|@uri');id=$(sed 's/../%&/g' <<<"$CARD_KEY_ID")"
dist="$work/dist"
mkdir "$dist"
for name in "${INSTALLERS[@]}"; do
    name="${name//@VERSION@/$version}"
    [ -f "$work/unsigned/$name" ] || die "the build has no $name"
    if [ "$CODE_SIGNING" = no ]; then
        cp "$work/unsigned/$name" "$dist/$name"
        continue
    fi
    say "Signing $name (the card asks for its PIN)"
    osslsigncode sign \
        -pkcs11module "$CARD_MODULE" \
        -pkcs11cert "$pkcs11;type=cert" -key "$pkcs11;type=private" \
        -ac "$INTERMEDIATE" -h sha256 -n "$NAME" -i "$URL" \
        -ts "$TIMESTAMP_URL" \
        -in "$work/unsigned/$name" -out "$dist/$name"
    osslsigncode verify -CAfile "$CA_BUNDLE" -TSA-CAfile "$CA_BUNDLE" \
        -in "$dist/$name" >"$work/verify.txt" 2>&1 || {
        cat "$work/verify.txt" >&2
        die "the signature of $name does not verify"
    }
done

# After the code signature, which changes the files.
say "Signing the update (the update key asks for its password)"
sign() {
    rsign sign -s "$UPDATE_KEY" -t "$2" -x "$1.minisig2" "$1" >/dev/null
    rsign verify -q -p "$pub" -x "$1.minisig2" "$1" || die "$1: not signed with the key in $pub"
}
(cd "$dist" && sha256sum -- * >"$work/SHA256SUMS" && mv "$work/SHA256SUMS" .)
# The apps insist on exactly this comment.
sign "$dist/SHA256SUMS" "$PRODUCT $tag"
cat "$dist/SHA256SUMS"

if [ "${DRY_RUN:-0}" = 1 ]; then
    mkdir -p "$here/build"
    rm -rf "$here/build/release"
    cp -r "$dist" "$here/build/release"
    say "Dry run: nothing uploaded, see packaging/windows/build/release"
    exit 0
fi

# ---- Publishing ----------------------------------------------------------------
if [ -z "${BUNNY_STORAGE_PASSWORD:-}" ]; then
    [ -r ~/.bunny-api-key ] || die "set BUNNY_STORAGE_PASSWORD or provide ~/.bunny-api-key"
    BUNNY_STORAGE_PASSWORD="$(curl -fsS -H "AccessKey: $(cat ~/.bunny-api-key)" \
        https://api.bunny.net/storagezone/1939332 | jq -r .Password)"
fi
export BUNNY_STORAGE_PASSWORD
unsigned=""
[ "$CODE_SIGNING" = yes ] || unsigned=", not code-signed,"
read -r -p "Publish $NAME $version$unsigned to every user? [y/N] " answer
[[ "$answer" == [yY]* ]] || die "nothing uploaded"
"$root/packaging/publish.sh" "$PRODUCT" "$tag" "$dist"

say "Checking what is served"
for file in "$dist"/*; do
    name="$(basename "$file")"
    curl -fsS --retry 3 -o "$work/served" "https://get.gleem.gg/$PRODUCT/$tag/$name"
    cmp "$file" "$work/served" || die "$name is served differently"
done
# Only the installers: GitHub shows their checksums itself, and Crossfade's
# release.yml puts a SHA256SUMS of its own there.
for name in "${INSTALLERS[@]}"; do
    gh release upload "$tag" -R "$REPO" "$dist/${name//@VERSION@/$version}"
done
say "Published https://get.gleem.gg/$PRODUCT/$tag/"

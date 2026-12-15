#!/usr/bin/env bash
#
# Uploads a release to get.gleem.gg (Bunny storage zone gleem-cli), where the
# app looks for updates and the website for downloads:
#
#   BUNNY_STORAGE_PASSWORD=... packaging/publish.sh <path> <version> <dist-dir>
#
#   /<path>/<version>/...   everything in <dist-dir>, never changed again
#   /<path>/latest          "<version>", written last
#
# so nobody sees a `latest` that points at a half-uploaded release. The CDN
# keeps version folders for 30 days and `latest` for 60 seconds, which is why
# a published version is never replaced: bump the version instead.
#
# KEEP=<n> removes all but the newest n versions afterwards; only for
# nightlies.
#
# From the gleem CLI's packaging/publish.sh, for apps without an install
# script and with post-quantum signatures (SHA256SUMS.minisig2). The same in
# Gleem Crossfade, Demilune and Desktop.
set -euo pipefail

path="${1:?path, e.g. crossfade or crossfade/nightly}"
version="${2:?version, e.g. v1.2.3}"
dist="${3:?dist directory}"

: "${BUNNY_STORAGE_PASSWORD:?the gleem-cli storage zone password}"
base="${BUNNY_STORAGE_URL:-https://storage.bunnycdn.com/gleem-cli}/${path}"

die() { echo "publish: $*" >&2; exit 1; }

[[ "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || die "no version: $version"
for required in SHA256SUMS SHA256SUMS.minisig2; do
    [ -f "$dist/$required" ] || die "$dist/$required is missing"
done
(cd "$dist" && sha256sum --quiet -c SHA256SUMS) || die "SHA256SUMS does not match the files"
if [ -n "${KEEP:-}" ]; then
    [[ "$path" == */nightly && "$KEEP" =~ ^[1-9][0-9]*$ ]] || die "KEEP is only for nightlies"
fi

api() { curl -fsS --retry 3 -H "AccessKey: ${BUNNY_STORAGE_PASSWORD}" "$@"; }

put() {
    local file="$1" target="$2" sum
    # Bunny refuses a body that does not hash to this, so a truncated
    # transfer fails here instead of being served.
    sum="$(sha256sum "$file" | cut -d' ' -f1 | tr '[:lower:]' '[:upper:]')"
    api -o /dev/null -X PUT -H "Checksum: ${sum}" \
        -H 'Content-Type: application/octet-stream' \
        --data-binary "@${file}" "${base}/${target}"
    echo "  ${path}/${target}"
}

# The folder listing, not a file in it: an upload that broke off counts too.
if api "${base}/${version}/" | jq -e 'length > 0' >/dev/null; then
    [ "${FORCE:-0}" = 1 ] || die "${path} ${version} is already there; bump the version"
fi

echo "Publishing ${path} ${version}"
for file in "$dist"/*; do
    put "$file" "${version}/$(basename "$file")"
done
pointer="$(mktemp)"
trap 'rm -f "$pointer"' EXIT
printf '%s\n' "$version" > "$pointer"
put "$pointer" latest

if [ -n "${KEEP:-}" ]; then
    api "${base}/" |
        jq -r --arg current "$version" --argjson keep "$KEEP" '
            [.[] | select(.IsDirectory and (.ObjectName | test("^v[0-9]")))]
            | sort_by(.DateCreated) | reverse | .[$keep:][]
            | .ObjectName | select(. != $current)' |
        while read -r old; do
            api -o /dev/null -X DELETE "${base}/${old}/"
            echo "  removed ${path}/${old}"
        done
fi

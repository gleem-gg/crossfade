#!/bin/sh
# Fetch the parts of the VST3 SDK the host builds against (MIT licensed),
# pinned to a release. build.ps1 pins the same release; keep them in step.
set -eu
TAG=v3.8.1_build_84
dest=${1:-"$(dirname "$0")/vst3sdk"}
mkdir -p "$dest"
for pair in pluginterfaces:4f547e8e102b47de4a8b8aaf343c73b700786372 \
            public.sdk:586dc5e6c8012c3e4b01c79389375cbe96bdb1da; do
    name=${pair%%:*}
    commit=${pair#*:}
    repo=$(echo "$name" | tr . _)
    if [ ! -d "$dest/$name/.git" ]; then
        git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$TAG" \
            "https://github.com/steinbergmedia/vst3_$repo.git" "$dest/$name"
    fi
    actual=$(git -C "$dest/$name" rev-parse HEAD)
    if [ "$actual" != "$commit" ]; then
        echo "$name: expected $commit, got $actual" >&2
        exit 1
    fi
done

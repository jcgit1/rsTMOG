#!/usr/bin/env bash
# Rebuild the archive we send to someone whose disk page is missing numbers.
# The archive contains HOW-TO.txt from this folder and scripts/disk-report/collect.sh.
set -euo pipefail
cd "$(dirname "$0")/../.."

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
dest=$stage/rstmog-disk-report-kit
mkdir -p "$dest"
cp scripts/disk-report/collect.sh "$dest/collect.sh"
cp packaging/disk-report-kit/HOW-TO.txt "$dest/HOW-TO.txt"
chmod 755 "$dest/collect.sh"
chmod 644 "$dest/HOW-TO.txt"

out=packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz
tar -C "$stage" -czf "$out" rstmog-disk-report-kit
sha256sum "$out" > packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz.sha256
echo "Wrote $out"
cat packaging/disk-report-kit/rstmog-disk-report-kit.tar.gz.sha256

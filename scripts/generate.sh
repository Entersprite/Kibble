#!/usr/bin/env bash
# Regenerate Kibble.xcodeproj from project.yml. Run after changing project.yml
# or adding files outside the SwiftPM package.
set -euo pipefail
cd "$(dirname "$0")/.."
./scripts/build-rust-core.sh
exec xcodegen generate

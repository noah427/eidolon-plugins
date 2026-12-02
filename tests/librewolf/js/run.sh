#!/usr/bin/env bash
# The shipped extension's page-facing action outcomes, with no browser and no
# network. The real background.js is loaded into Node with a fake `browser`; the
# code strings it injects are then actually run against a fake DOM, so this is the
# browser half under test, not a Rust stand-in and not a mock of the observation.
set -euo pipefail
cd "$(dirname "$0")/../../.."
node tests/librewolf/js/outcome.test.js
node tests/librewolf/js/sharing.test.js

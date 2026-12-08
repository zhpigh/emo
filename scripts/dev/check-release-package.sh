#!/bin/sh
# Offline. Never execute or extract the target; --build-dir is a preflight only.
exec python3 -I "$(dirname "$0")/lib/release-package.py" check "$@"

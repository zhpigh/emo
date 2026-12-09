#!/bin/sh
# Stage target/release/{emo,emo-mcp,emo-daemon} and a sibling .tar.gz.
# Both output names must be new. Never run a payload or publish a release.
exec python3 -I "$(dirname "$0")/lib/release-package.py" stage "$@"

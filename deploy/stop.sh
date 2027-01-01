#!/bin/bash
set -eu
exec /bin/bash "$(dirname "$0")/start.sh" stop

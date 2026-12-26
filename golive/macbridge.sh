#!/bin/sh
# Compatibility entry point for the Mac build, seat and hub commands.
exec sh "$(dirname "$0")/account.sh" --macbridge "$@"

#!/bin/sh
# Run the newly built checks on the whole checkout before packing it.
set -eu
checks=$1
base=${HGL_AI_BASE_SHA:-none}
if [ "$base" = none ]; then
    base=${HGL_AI_STRUCTURE_BASE:-}
    if [ -z "$base" ]; then
        base=$(git rev-parse --verify -q 'refs/remotes/origin/main^{commit}') ||
            base=$(git rev-parse --verify 'refs/heads/main^{commit}')
    fi
fi

"$checks" change --base "$base"
"$checks" contracts --base "$base"
"$checks" units
"$checks" literals

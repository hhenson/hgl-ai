# Sourced by both fixture steps. Gate and explicit builds have no path offer.
fixture_skips=
if [ -n "${HGL_AI_CHANGED_PATHS:-}" ] && [ -n "${HGL_AI_CHANGED_ALL:-}" ]; then
    fixture_skips=$(cargo run --quiet --locked -p hgl-ai-ci -- test-workspace --fixture-skips) || fixture_skips=
fi
unset HGL_AI_CHANGED_PATHS HGL_AI_CHANGED_ALL

# Keep the literal Cargo commands visible to the inventory. All commands select
# exactly one package, followed by --features and the target. Fail on drift.
fixture() {
    if [ "$1 $2 $3 $4" != "cargo test --locked -p" ] || [ "$6" != "--features" ]; then
        echo "unexpected fixture command: $*" >&2
        return 1
    fi
    case " $fixture_skips " in
        *" $5 "*) echo "fixture skipped: $5 $8 ${9:-}"; return 0 ;;
    esac
    # Bash time is built in on both platforms. Preserve Cargo's exit code.
    /bin/bash -c 'TIMEFORMAT="fixture $5 $8 ${9:-} elapsed_s=%3R"; time "$@"' fixture "$@"
}

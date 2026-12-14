#!/bin/bash
# CMake passes the compiler as argv[1]. A direct driver runs us as CXX.
if [[ -n ${HGL_AI_REAL_CXX:-} ]]; then
    compiler=$HGL_AI_REAL_CXX
else
    compiler=$1
    shift
fi
plain() { exec "$compiler" "$@"; }
[[ -x $HGL_AI_CCACHE && -z ${CCACHE_DISABLE:-} ]] || plain "$@"

# The driver builds a fresh PCH under each job's native toolchain.
# Hash its preprocessed inputs once, including macro definitions and line
# markers. PCH binaries themselves contain ephemeral paths and timestamps.
# Only handle the driver's exact trailing arguments. An unfamiliar layout
# or failed fingerprint leaves the normal compiler in charge.
if [[ $# -ge 5 && ${@: -5:1} == -x && ${@: -4:1} == c++-header && ${@: -2:1} == -o ]]; then
    output=${!#}
    rm -f "$output.sum"
    (
        set -o pipefail
        cd "$CCACHE_BASEDIR" || exit 1
        args=()
        for arg in "${@:1:$#-2}"; do
            args+=("${arg#"$CCACHE_BASEDIR"/}")
        done
        "$compiler" "${args[@]}" -E -dD -C -Werror=date-time |
            "$HGL_AI_CCACHE" --hash-file - > "$output.sum.tmp"
    ) 2>/dev/null && mv "$output.sum.tmp" "$output.sum"
    plain "$@"
fi

# Leave probing, preprocessing and linking alone.
extra=()
case " $* " in
    *" -E "*) plain "$@" ;;
    *" -c "*) ;;
    *) plain "$@" ;;
esac
case " $* " in
    *" -include "*)
        # ccache requires time_macros to consume a PCH. Reject time
        # macros on this path and compile normally if the check fails.
        export CCACHE_PCH_EXTSUM=1 CCACHE_SLOPPINESS=time_macros
        extra+=(-Werror=date-time)
        ;;
esac
# Ninja requests full dependencies. Avoid an extra preprocessor pass on
# misses. Map debug paths instead of accepting another job's absolute cwd.
export CCACHE_DEPEND=1
"$HGL_AI_CCACHE" "$compiler" "-fdebug-prefix-map=$PWD=." "$@" "${extra[@]}" && exit 0
plain "$@"

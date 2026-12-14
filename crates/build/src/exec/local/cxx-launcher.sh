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

# Leave probing, preprocessing, PCH generation and linking alone.
case " $* " in
    *" -E "*|*"c++-header "*) plain "$@" ;;
    *" -c "*) ;;
    *) plain "$@" ;;
esac

# PCH consumers can observe absolute header paths and time macros even
# in system headers. Do not normalize a PCH or suppress ccache's checks.
# Count bypassed objects so the step summary shows the coverage gap.
bypass() {
    printf '# bypass\n' >> "$CCACHE_STATSLOG" || :
    plain "$@"
}
for arg in "$@"; do
    case "$arg" in
        -include*|-imacros*|-Xclang|-Xpreprocessor|-Wp,*|@*|*.pch|*.gch|-B*|-specs*|--specs*|-wrapper)
            bypass "$@" ;;
    esac
done

# GCC's driver is only part of the compiler. Resolve its actual front end
# and assembler in this invocation's environment. Hash both with the driver.
if [[ $HGL_AI_CXX_HOST == linux ]]; then
    [[ -z ${GCC_EXEC_PREFIX+x} && -z ${COMPILER_PATH+x} ]] || bypass "$@"
    resolve() {
        local tool
        tool=$("$compiler" "-print-prog-name=$1") || return 1
        if [[ $tool == "$1" ]]; then
            tool=$(type -P "$tool") || return 1
        fi
        [[ $tool == /* && $tool != *:* && -f $tool && -x $tool ]] || return 1
        printf '%s' "$tool"
    }
    frontend=$(resolve cc1plus) && assembler=$(resolve as) || bypass "$@"
    export CCACHE_EXTRAFILES="$frontend:$assembler"
elif [[ $HGL_AI_CXX_HOST != macos ]]; then
    bypass "$@"
fi

# Ninja requests full dependencies. Map debug paths only. Keep semantic
# paths intact. ccache handles misses and propagates the compiler's status.
export CCACHE_DEPEND=1
exec "$HGL_AI_CCACHE" "$compiler" "-fdebug-prefix-map=$PWD=." "$@"

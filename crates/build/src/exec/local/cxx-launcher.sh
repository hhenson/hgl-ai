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
# Append one record per object. Keep the original call header and never
# put arguments or paths in the reason.
bypass() {
    printf '# bypass\n#hgl-%s\n' "$1" >> "$CCACHE_STATSLOG" || :
    shift
    plain "$@"
}
# Inspect the whole invocation, even if an unrelated bypass flag comes
# first. The generated Ninja rule pairs -Winvalid-pch with -include.
# A forced include alone does not establish a PCH request.
flag_bypass() {
    local arg previous= warn_pch=false forced_include=false
    for arg in "$@"; do
        case "$arg" in
            -include-pch|-include-pch=*|-include*.pch|-include*.gch) bypass explicit-pch "$@" ;;
            -Winvalid-pch) warn_pch=true ;;
            -include*) forced_include=true ;;
            *.pch|*.gch) [[ $previous != -include ]] || bypass explicit-pch "$@" ;;
        esac
        previous=$arg
    done
    if [[ $warn_pch == true && $forced_include == true ]]; then
        bypass explicit-pch "$@"
    fi
    bypass other "$@"
}
for arg in "$@"; do
    case "$arg" in
        -fdeps-*|-include*|-imacros*|-Xclang|-Xpreprocessor|-Wp,*|@*|*.pch|*.gch|-B*|-specs*|--specs*|-wrapper)
            flag_bypass "$@" ;;
    esac
done

# GCC's driver is only part of the compiler. Resolve its actual front end
# and assembler in this invocation's environment. Hash both with the driver.
if [[ $HGL_AI_CXX_HOST == linux ]]; then
    [[ -z ${GCC_EXEC_PREFIX+x} && -z ${COMPILER_PATH+x} ]] || bypass other "$@"
    # A source #include can silently load a sibling .gch. GCC can omit
    # that file from -MD, even after recording a plain-header dependency.
    # Ask GCC itself before lookup. Keep probe output away from Ninja's
    # object and depfile. Only a successful, marker-free probe permits reuse.
    no_implicit_pch() {
        local -a args=() result
        while (( $# )); do
            case "$1" in
                -o|-MF|-MT|-MQ) shift || return 1 ;;
                -o*|-MD|-MMD|-MP|-MF*|-MT*|-MQ*|-c) ;;
                -|-P|-fpreprocessed|-fdirectives-only|-save-temps*|--*) return 1 ;;
                *) args+=("$1") ;;
            esac
            shift || return 1
        done
        # Without -MD, GCC can append dependency rules to files named in
        # the environment. Only the real compilation may use those settings.
        (
            unset DEPENDENCIES_OUTPUT SUNPRO_DEPENDENCIES || exit 1
            exec "$compiler" "${args[@]}" -E -fpch-preprocess
        ) 2>/dev/null |
            LC_ALL=C grep -q '^#pragma GCC pch_preprocess'
        result=("${PIPESTATUS[@]}")
        # grep -q may close the pipe before GCC finishes. Only a positive
        # marker gets this label. Probe errors still bypass as "other".
        if [[ ${result[1]} == 0 ]]; then
            return 2
        fi
        [[ ${result[0]} == 0 && ${result[1]} == 1 ]]
    }
    no_implicit_pch "$@" || {
        [[ $? != 2 ]] || bypass implicit-pch "$@"
        bypass other "$@"
    }
    resolve() {
        local tool
        tool=$("$compiler" "-print-prog-name=$1") || return 1
        if [[ $tool == "$1" ]]; then
            tool=$(type -P "$tool") || return 1
        fi
        [[ $tool == /* && $tool != *:* && -f $tool && -x $tool ]] || return 1
        printf '%s' "$tool"
    }
    frontend=$(resolve cc1plus) && assembler=$(resolve as) || bypass other "$@"
    export CCACHE_EXTRAFILES="$frontend:$assembler"
elif [[ $HGL_AI_CXX_HOST == macos ]]; then
    # Only Apple's system drivers dispatch to the clang++ hashed by xcrun.
    # A PATH-selected GNU compiler would also need the GCC checks above.
    case "$(type -P -- "$compiler")" in
        /usr/bin/clang++|/usr/bin/c++) ;;
        *) bypass other "$@" ;;
    esac
else
    bypass other "$@"
fi

# Ninja requests full dependencies. Map debug paths only. Keep semantic
# paths intact. ccache handles misses and propagates the compiler's status.
export CCACHE_DEPEND=1
exec "$HGL_AI_CCACHE" "$compiler" "-fdebug-prefix-map=$PWD=." "$@"

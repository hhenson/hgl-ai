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
# Each marker fits the original nine-byte "# bypass\n" budget. Unlike a
# ccache input header it has no space after '#', so filenames cannot collide.
bypass() {
    printf '#hgl:%s\n' "$1" >> "$CCACHE_STATSLOG" || :
    shift
    plain "$@"
}
# Inspect the whole invocation, even if an unrelated bypass flag comes
# first. The generated Ninja rule pairs -Winvalid-pch with -include.
# A forced include alone does not establish a PCH request.
explicit_pch() {
    local arg warn_pch=false forced_include=false
    local -a forwarded=() parts
    # Collect forwarded arguments in order. In particular the operand of
    # -Xclang -dependency-file can arrive behind a second -Xclang.
    while (( $# || ${#forwarded[@]} )); do
        if (( ! $# )); then
            set -- "${forwarded[@]}"
            forwarded=()
        fi
        arg=$1
        shift
        case "$arg" in
            --) set -- ;;
            -o|-MF|-MT|-MQ|-MJ|-D|-U|-I|-F|-B|-x|-isystem|-iquote|-idirafter|-imacros|-isysroot|--sysroot|-target|-arch|-Xassembler|-Xlinker|-stdlib++-isystem|-serialize-diagnostics|\
            -dependency-file|-dependency-dot|-header-include-file|-serialize-diagnostic-file|-main-file-name|-triple|-target-cpu|-target-feature|-resource-dir)
                shift || return 1 ;;
            -Wp,*)
                IFS=, read -r -a parts <<< "${arg#-Wp,}"
                forwarded+=("${parts[@]}") ;;
            -Xclang|-Xpreprocessor)
                forwarded+=("$1")
                shift || return 1 ;;
            -include-pch|-include-pch=*|-include*.pch|-include*.gch) return 0 ;;
            -Winvalid-pch) warn_pch=true ;;
            -include)
                case "$1" in *.pch|*.gch) return 0 ;; esac
                shift || return 1
                forced_include=true ;;
            -include*) forced_include=true ;;
        esac
    done
    [[ $warn_pch == true && $forced_include == true ]]
}
for arg in "$@"; do
    case "$arg" in
        -fdeps-*|-include*|-imacros*|-Xclang|-Xpreprocessor|-Wp,*|@*|*.pch|*.gch|-B*|-specs*|--specs*|-wrapper)
            if explicit_pch "$@"; then bypass exp "$@"; fi
            bypass oth "$@" ;;
    esac
done

# GCC's driver is only part of the compiler. Resolve its actual front end
# and assembler in this invocation's environment. Hash both with the driver.
if [[ $HGL_AI_CXX_HOST == linux ]]; then
    [[ -z ${GCC_EXEC_PREFIX+x} && -z ${COMPILER_PATH+x} ]] || bypass oth "$@"
    # A source #include can silently load a sibling .gch. GCC can omit
    # that file from -MD, even after recording a plain-header dependency.
    # Ask GCC itself before lookup. Keep probe output away from Ninja's
    # object and depfile. Only a successful, marker-free probe permits reuse.
    no_implicit_pch() {
        local -a args=() result
        local pattern='^#pragma GCC pch_preprocess[[:blank:]]+"([^"\\]|\\.)+"[[:blank:]]*$'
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
        # Stream every prefix match to the strict check. A lookalike can
        # precede the real marker. Only a clean probe with no prefix may hit.
        (
            unset DEPENDENCIES_OUTPUT SUNPRO_DEPENDENCIES || exit 1
            exec "$compiler" "${args[@]}" -E -fpch-preprocess
        ) 2>/dev/null |
            LC_ALL=C grep '^#pragma GCC pch_preprocess' |
            LC_ALL=C grep -Eq "$pattern"
        result=("${PIPESTATUS[@]}")
        [[ ${result[2]} == 0 ]] && return 2
        [[ ${result[0]} == 0 && ${result[1]} == 1 && ${result[2]} == 1 ]]
    }
    no_implicit_pch "$@" || {
        [[ $? != 2 ]] || bypass imp "$@"
        bypass oth "$@"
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
    frontend=$(resolve cc1plus) && assembler=$(resolve as) || bypass oth "$@"
    export CCACHE_EXTRAFILES="$frontend:$assembler"
elif [[ $HGL_AI_CXX_HOST == macos ]]; then
    # Only Apple's system drivers dispatch to the clang++ hashed by xcrun.
    # A PATH-selected GNU compiler would also need the GCC checks above.
    case "$(type -P -- "$compiler")" in
        /usr/bin/clang++|/usr/bin/c++) ;;
        *) bypass oth "$@" ;;
    esac
else
    bypass oth "$@"
fi

# Ninja requests full dependencies. Map debug paths only. Keep semantic
# paths intact. ccache handles misses and propagates the compiler's status.
export CCACHE_DEPEND=1
exec "$HGL_AI_CCACHE" "$compiler" "-fdebug-prefix-map=$PWD=." "$@"

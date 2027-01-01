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
# Keep within the original nine-byte "# bypass\n" budget. ccache logs
# filenames verbatim, so use a byte that cannot occur even after a newline.
bypass() {
    printf '#\0:%s\n' "$1" >> "$CCACHE_STATSLOG" || :
    shift
    plain "$@"
}
# Inspect the whole invocation, even if an unrelated bypass flag comes
# first. The generated Ninja rule pairs -Winvalid-pch with -include.
# A forced include alone does not establish a PCH request.
explicit_pch() {
    local arg part first warn_pch=false forced_include=false forwarded=false
    local -a cpp=() clang=() parts
    # The driver expands response files even in operand positions. Never
    # guess their contents or read a compiler input a second time.
    for arg in "$@"; do
        [[ $arg != @* ]] || return 2
    done
    # Clang passes -Wp and -Xpreprocessor before the -Xclang group.
    # Driver-generated options separate the groups.
    while (( $# || ${#cpp[@]} || ${#clang[@]} )); do
        if (( ! $# )); then
            if (( ${#cpp[@]} )); then
                set -- "${cpp[@]}"
                cpp=()
            else
                set -- "${clang[@]}"
                clang=()
            fi
            forwarded=true
        fi
        arg=$1
        shift
        case "$arg" in
            --) set -- ;;
            -o|-MF|-MT|-MQ|-MJ|-D|-U|-I|-F|-B|-x|-isystem|-iquote|-idirafter|-imacros|-isysroot|--sysroot|-target|-arch|-Xassembler|-Xlinker|-stdlib++-isystem|-serialize-diagnostics|\
            -iframework|-iframeworkwithsysroot|-iprefix|-iwithprefix|-iwithprefixbefore|-iwithsysroot|-isystem-after|-cxx-isystem|-ivfsoverlay|-vfsoverlay|-ivfsstatcache|\
            -index-store-path|-index-unit-output-path|-working-directory|-L|-T|-dsym-dir|-dumpdir|-fmodules-user-build-path|-module-dependency-dir|-gen-cdb-fragment-path|-iapinotes-modules|-iapinotes-path|\
            -dependency-file|-dependency-dot|-header-include-file|-serialize-diagnostic-file|-main-file-name|-triple|-target-cpu|-target-feature|-resource-dir|\
            -fdebug-compilation-dir|-fcoverage-compilation-dir|-fmodule-name|-fmodule-map-file|-ferror-limit|-mllvm)
                shift || return 2 ;;
            -Wp,*)
                [[ $forwarded == false && $arg != *$'\n'* ]] || return 2
                IFS=, read -r -a parts <<< "${arg#-Wp,}"
                # Clang drops empty fields before translating a leading
                # -MD or -MMD and its filename to dependency output.
                first=true
                for part in "${parts[@]}"; do
                    [[ -n $part ]] || continue
                    if [[ $first == true ]]; then
                        case "$part" in -MD|-MMD) break ;; esac
                        first=false
                    fi
                    cpp+=("$part")
                done ;;
            -Xclang)
                [[ $forwarded == false ]] || return 2
                clang+=("$1")
                shift || return 1 ;;
            -Xpreprocessor)
                [[ $forwarded == false ]] || return 2
                cpp+=("$1")
                shift || return 1 ;;
            # Clang parses -include-pch=name as -include with file -pch=name.
            -include-pch|-include*.pch|-include*.gch) return 0 ;;
            -Winvalid-pch) warn_pch=true ;;
            -include)
                case "$1" in *.pch|*.gch) return 0 ;; esac
                shift || return 1
                forced_include=true ;;
            -include*) forced_include=true ;;
            -fno-pch-timestamp|-fno-validate-pch|-fpch-instantiate-templates) ;;
            -MP|-MG|-MD|-MMD|-P|-H|-E|-v|-w|-D?*|-U?*|-I?*|-W*|-*=*) ;;
            -*) # An unfamiliar cc1 option may consume the following flag.
                [[ $forwarded == false || $# == 0 ]] || return 2 ;;
        esac
    done
    [[ $warn_pch == true && $forced_include == true ]]
}
ambiguous=false
saw_bypass=false
for arg in "$@"; do
    case "$arg" in
        -fdeps-*|-include*|-imacros*|-Xclang|-Xpreprocessor|-Wp,*|@*|*.pch|*.gch|-B*|-specs*|--specs*|-wrapper)
            if explicit_pch "$@"; then
                bypass exp "$@"
            elif [[ $? == 2 ]]; then
                bypass unk "$@"
            fi
            bypass oth "$@" ;;
        *$'\n# '*) ambiguous=true ;;
        bypass) saw_bypass=true ;;
        # This call's program needs its absolute __FILE__. Its paths, and so its
        # key, stay as the build system gave them.
        -DHGL_AI_ABSOLUTE_PATHS|-DHGL_AI_ABSOLUTE_PATHS=*) unset CCACHE_BASEDIR ;;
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
        # GCC can only use a PCH before the first C++ token. After that,
        # even an exact marker can be text inside a raw string. Keep scanning
        # past lookalike directives. GCC quotes the path without escaping it.
        (
            unset DEPENDENCIES_OUTPUT SUNPRO_DEPENDENCIES || exit 1
            exec "$compiler" "${args[@]}" -E -fpch-preprocess
        ) 2>/dev/null |
            LC_ALL=C awk '
                !source && /^#pragma GCC pch_preprocess[[:blank:]]+".+"[[:blank:]]*$/ {
                    marker = 1
                    exit
                }
                /^#pragma GCC pch_preprocess/ { prefix = 1 }
                !source && /^[[:blank:]]*[^#[:blank:]]/ { source = 1 }
                END {
                    if (marker) exit 42
                    if (prefix) exit 1
                }
            '
        result=("${PIPESTATUS[@]}")
        [[ ${result[1]} == 42 ]] && return 2
        [[ ${result[0]} == 0 && ${result[1]} == 0 ]]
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
    # Only the clang++ that xcrun named and hashed, and Apple's system drivers that
    # dispatch to it.
    # A PATH-selected GNU compiler would also need the GCC checks above.
    case "$(type -P -- "$compiler")" in
        /usr/bin/clang++|/usr/bin/c++) ;;
        "${HGL_AI_CXX_APPLE:-/usr/bin}"/clang++|"${HGL_AI_CXX_APPLE:-/usr/bin}"/c++) ;;
        *) bypass oth "$@" ;;
    esac
else
    bypass oth "$@"
fi

# ccache writes filenames verbatim. Flag a possible embedded record header
# before it becomes indistinguishable from two complete calls in the log.
if [[ $ambiguous == true && -n ${CCACHE_STATSLOG:-} ]]; then
    # A single flag costs no log bytes, even at the shared cutoff.
    /bin/mkdir "$CCACHE_STATSLOG.ambiguous" 2>/dev/null || :
elif [[ $saw_bypass == true && -n ${CCACHE_STATSLOG:-} ]]; then
    # Only these calls can disambiguate their own "# bypass" header.
    # Leave unrelated records, including direct ccache calls, in the main log.
    export CCACHE_STATSLOG="$CCACHE_STATSLOG.literal"
fi

# Key each call on its preprocessed source. The direct and depend modes trust
# the list of headers of an earlier compile: -MMD leaves system headers out of
# it, and no list names a new header that now hides one of them.
# Map debug paths only and keep semantic paths intact. The mapped directory is
# the only one that the debug information holds, so it is not part of the key.
# ccache handles misses and propagates the compiler's status.
unset CCACHE_DEPEND CCACHE_DIRECT CCACHE_HASHDIR
export CCACHE_NODIRECT=1 CCACHE_NOHASHDIR=1
exec "$HGL_AI_CCACHE" "$compiler" "-fdebug-prefix-map=$PWD=." "$@"

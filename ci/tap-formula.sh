#!/usr/bin/env bash
# The Homebrew formula of a release.
#
#   ci/tap-formula.sh formula --version V --repo OWNER/NAME --checksums DIR --out FILE
#     Render packaging/hgl-ai.rb.tmpl with the digests of
#     DIR/hgl-ai-V-<target>.tar.gz.sha256, for each target that the template names.
#
#   ci/tap-formula.sh check --rendered FILE --found FILE [--bottle FILE]
#     Print `exact` where the found formula is the rendered one, or `stanza` where it is
#     that and the stanza of the given bottle. Anything else is an error: the stanza is
#     Ruby that Homebrew runs, so not one line of it may differ.
set -euo pipefail

fail() { echo "tap-formula: $*" >&2; exit 1; }
usage() { echo 'usage: ci/tap-formula.sh formula|check OPTIONS (see its head)' >&2; exit 2; }
. "$(dirname "$0")/sha256.sh"

# The bottle goes after this line of the formula and the empty one that follows it.
anchor=$'  license "MIT"\n\n'
bottle_tag=arm64_tahoe

command=${1:-}
[[ $# -gt 0 ]] && shift
version='' repo='' checksums='' out='' rendered='' found='' bottle=''
while (($#)); do
  [[ $# -ge 2 ]] || usage
  case $1 in
    --version) version=$2 ;;
    --repo) repo=$2 ;;
    --checksums) checksums=$2 ;;
    --out) out=$2 ;;
    --rendered) rendered=$2 ;;
    --found) found=$2 ;;
    --bottle) bottle=$2 ;;
    *) usage ;;
  esac
  shift 2
done

# A whole file with the newlines at its end, which `$(...)` alone drops.
text() {
  whole=$(cat -- "$1" && echo x) || fail "cannot read $1"
  whole=${whole%x}
}

formula() {
  [[ -n $repo && -n $checksums && -n $out ]] || usage
  [[ $version =~ ^[1-9][0-9]{3}\.([1-9]|1[0-2])\.[1-9][0-9]*$ ]] ||
    fail "'$version' is not a YEAR.MONTH.COUNT version"
  [[ $repo =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || fail "'$repo' is not OWNER/NAME"
  local target targets archive digest name
  text "$(dirname "$0")/../packaging/hgl-ai.rb.tmpl"
  whole=${whole//'{{repo}}'/$repo}
  whole=${whole//'{{version}}'/$version}
  targets=$(grep -oE '\{\{sha256:[a-z0-9_-]+\}\}' <<< "$whole" | sed -E 's/.*:(.*)\}\}/\1/' | sort -u)
  for target in $targets; do
    archive="hgl-ai-$version-$target.tar.gz"
    read -r digest name < "$checksums/$archive.sha256" || fail "no digest of $archive"
    [[ $digest =~ ^[0-9a-f]{64}$ ]] || fail "$archive.sha256 holds no SHA-256"
    # A `*` before the name marks a file that was read as binary.
    [[ ${name#\*} == "$archive" ]] || fail "$archive.sha256 is of '$name'"
    whole=${whole//"{{sha256:$target}}"/$digest}
  done
  [[ $whole != *'{{'* ]] || fail 'the template holds a placeholder that is not known'
  printf '%s' "$whole" > "$out"
}

check() {
  [[ -n $rendered && -n $found ]] || usage
  local want got head tail stanza base digest lines
  text "$rendered"; want=$whole
  text "$found"; got=$whole
  if [[ $got == "$want" ]]; then echo exact; return; fi
  differs() { fail 'the formula in the tap differs from the rendered one'; }
  head=${want%%"$anchor"*}$anchor
  tail=${want#*"$anchor"}
  [[ $want == "$head$tail" && $tail != *"$anchor"* ]] ||
    fail 'the rendered formula does not hold its licence line exactly once'
  [[ $got == "$head"*"$tail" && ${#got} -gt ${#want} ]] || differs
  stanza=${got#"$head"}
  stanza=${stanza%"$tail"}
  [[ -n $bottle ]] || fail 'the formula has a bottle stanza, and no bottle is given to verify it'
  digest=$(sha256 "$bottle" | cut -d' ' -f1)
  base=$(grep -oE 'https://[^"]*/releases/download/[^/"]+/' <<< "$want" | sort -u)
  [[ -n $base && $base != *$'\n'* ]] || fail 'the rendered formula does not name one release'
  for lines in '' 'cellar: :any, ' 'cellar: :any_skip_relocation, '; do
    if [[ $stanza == "  bottle do
    root_url \"${base%/}\"
    sha256 $lines$bottle_tag: \"$digest\"
  end

" ]]; then echo stanza; return; fi
  done
  differs
}

case $command in
  formula | check) "$command" ;;
  *) usage ;;
esac

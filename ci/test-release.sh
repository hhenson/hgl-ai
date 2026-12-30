#!/usr/bin/env bash
# Release publication (design FORGE-12) against a stubbed GitHub: `gh` and `curl` are
# bash functions over state files, every mutating call is logged and asserted on.
# Run as `TMPDIR=... bash ci/test-release.sh` (GitHub runners use RUNNER_TEMP).
set -euo pipefail
cd "$(dirname "$0")/.."

base=${RUNNER_TEMP:-${TMPDIR:?Set TMPDIR for the release test}}
root=$(mktemp -d "$base/release-test.XXXXXX")
trap 'rm -rf "$root"' EXIT
export RUNNER_TEMP=$root STUB=$root/github GITHUB_OUTPUT=$root/output
export VERSION=2026.11.1 GITHUB_REPOSITORY=example/hgl-ai TAP_REPO=example/homebrew-tap
export RELEASE_TARGETS='x86_64-unknown-linux-musl aarch64-apple-darwin aarch64-unknown-linux-musl'
export RELEASE_COMMIT=0123456789abcdef0123456789abcdef01234567
export GITHUB_REF_TYPE=tag GITHUB_REF_NAME=$VERSION GITHUB_EVENT_NAME=push GITHUB_RUN_ID=500 GITHUB_RUN_ATTEMPT=1
export GITHUB_WORKFLOW_REF="$GITHUB_REPOSITORY/.github/workflows/release.yml@refs/tags/$VERSION"
export GITHUB_REF="refs/tags/$VERSION" BUILD_RUN=''
export GITHUB_SERVER_URL=https://github.example GITHUB_API_URL=https://api.example
export GH_TOKEN=repo-token TAP_APP_TOKEN=tap-token
musl=x86_64-unknown-linux-musl
darwin=aarch64-apple-darwin
arm=aarch64-unknown-linux-musl
. ci/sha256.sh
sha() { sha256 "$1" | cut -d' ' -f1; }
export -f sha sha256

# The verified packages. No step runs what is in them.
dist=$root/dist
mkdir "$dist"
(
  cd "$dist"
  for t in $musl $darwin $arm; do
    printf '%s archive\n' "$t" > "hgl-ai-$VERSION-$t.tar.gz"
    sha256 "hgl-ai-$VERSION-$t.tar.gz" > "hgl-ai-$VERSION-$t.tar.gz.sha256"
  done
)
files=()
for t in $musl $darwin $arm; do
  archive="hgl-ai-$VERSION-$t.tar.gz"
  files+=("$archive" "$archive.sha256" "$archive.sigstore.json")
done
# Scripted proof binds the digest and full ref. The last field identifies the build.
bundles() {
  local t archive
  for t in $musl $darwin $arm; do
    archive="$dist/hgl-ai-$VERSION-$t.tar.gz"
    printf '%s %s %s\n' "$(sha "$archive")" "$1" "$2" > "$archive.sigstore.json"
  done
}
: > "$root/empty"
bottle_name="hgl-ai-$VERSION.arm64_tahoe.bottle.tar.gz"
printf 'bottle\n' > "$root/bottle"
printf 'other bytes\n' > "$root/other"

# GitHub state: tag, release, assets + blobs/<id>, runs, jobs-<id>, artifacts-<id>,
# tap pulls, commits-<n>, tree/<ref>, branches. Mutations go to log; all calls to calls.
reset() {
  rm -rf "$STUB" "$GITHUB_OUTPUT"
  mkdir -p "$STUB/blobs" "$STUB/tree"
  echo "$RELEASE_COMMIT" > "$STUB/tag"
  echo 100 > "$STUB/next"
  echo '[]' > "$STUB/assets"
  echo '[]' > "$STUB/pulls"
  : > "$STUB/log"
  : > "$STUB/calls"
}
put_release() { jq -nc --argjson draft "$1" '{databaseId: 1, isDraft: $draft}' > "$STUB/release"; }
# put_asset NAME FILE [STATE]
put_asset() {
  local id digest
  id=$(cat "$STUB/next")
  echo $((id + 1)) > "$STUB/next"
  if [[ ${3:-uploaded} == starter ]]; then : > "$STUB/blobs/$id"; digest=null; else
    cp "$2" "$STUB/blobs/$id"
    digest="\"sha256:$(sha "$2")\""
  fi
  jq -c --arg name "$1" --argjson id "$id" --arg state "${3:-uploaded}" --argjson digest "$digest" \
    --argjson size "$(wc -c < "$STUB/blobs/$id")" \
    '. + [{id: $id, name: $name, state: $state, digest: $digest, size: $size}]' "$STUB/assets" > "$STUB/assets.new"
  mv "$STUB/assets.new" "$STUB/assets"
}
export -f put_asset
stub_fail() { printf 'Unexpected GitHub call: %s\n' "$*" | tee -a "$STUB/unexpected" >&2; return 99; }
stub_release() {
  local sub=$1 file
  [[ $2 == "$VERSION" && $3 == --repo && $4 == "$GITHUB_REPOSITORY" && $GH_TOKEN == repo-token ]] || stub_fail release "$@"
  case $sub in
    create) printf 'release create\n' >> "$STUB/log"
      jq -nc '{databaseId: 1, isDraft: true}' > "$STUB/release" ;;
    upload) file=$5; printf 'release upload %s\n' "$file" >> "$STUB/log"
      put_asset "${file##*/}" "$file" ;;
    edit) [[ $5 == --draft=false ]] || stub_fail release "$@"
      printf 'release edit --draft=false\n' >> "$STUB/log"
      jq -c '.isDraft = false' "$STUB/release" > "$STUB/release.new" && mv "$STUB/release.new" "$STUB/release" ;;
    *) stub_fail release "$@" ;;
  esac
}
stub_api() {
  local method=$1 path=$2 accept=$3 r="repos/$GITHUB_REPOSITORY" t="repos/$TAP_REPO" id ref
  shift 3
  case "$method $path" in
    *" graphql") if [[ -f $STUB/release ]]; then jq -c '{data: {repository: {release: .}}}' "$STUB/release"
      else echo '{"data":{"repository":{"release":null}}}'; fi ;;
    "GET $r/commits/refs/tags/$VERSION") jq -nc --arg sha "$(cat "$STUB/tag")" '{sha: $sha}' ;;
    "GET $r/releases/1/assets?per_page=100") cat "$STUB/assets" ;;
    "GET $r/releases/tags/$VERSION")
      jq -e '.isDraft == false' "$STUB/release" >/dev/null 2>&1 || { echo 'HTTP 404' >&2; return 1; }
      jq -c '{draft: false, assets: .}' "$STUB/assets" ;;
    "GET $r/releases/assets/"*)
      id=${path##*/}
      [[ $accept == 'Accept: application/octet-stream' && -f $STUB/blobs/$id ]] || stub_fail "$method" "$path"
      cat "$STUB/blobs/$id" ;;
    "DELETE $r/releases/assets/"*)
      id=${path##*/}
      jq -c --argjson id "$id" 'map(select(.id != $id))' "$STUB/assets" > "$STUB/assets.new"
      mv "$STUB/assets.new" "$STUB/assets" ;;
    "GET $r/actions/workflows/release.yml/runs?head_sha=$RELEASE_COMMIT&per_page=100")
      cat "$STUB/runs" 2>/dev/null || echo '{"workflow_runs":[]}' ;;
    "GET $r/actions/runs/"*"/jobs?filter=all&per_page=100")
      id=${path#"$r/actions/runs/"}; cat "$STUB/jobs-${id%%/*}" 2>/dev/null || echo '{"jobs":[]}' ;;
    "GET $r/actions/runs/"*"/artifacts?per_page=100")
      id=${path#"$r/actions/runs/"}; cat "$STUB/artifacts-${id%%/*}" 2>/dev/null || echo '{"artifacts":[]}' ;;
    "GET $t/pulls?head=example:codex/hgl-ai-$VERSION&base=main&state=all&per_page=100") cat "$STUB/pulls" ;;
    "GET $t/pulls/"*"/commits?per_page=100")
      id=${path#"$t/pulls/"}; cat "$STUB/commits-${id%%/*}" ;;
    "GET $t/contents/Formula/hgl-ai.rb?ref="*)
      ref=${path#*ref=}; ref=${ref//\//_}
      [[ -f $STUB/tree/$ref ]] || { echo 'HTTP 404' >&2; return 1; }
      if [[ $accept == 'Accept: application/vnd.github.raw+json' ]]; then cat "$STUB/tree/$ref"
      else jq -nc --arg sha "$(git hash-object "$STUB/tree/$ref")" '{sha: $sha}'; fi ;;
    "GET $t/git/ref/heads/main") echo '{"object":{"sha":"1111111111111111111111111111111111111111"}}' ;;
    "GET $t/git/ref/heads/"*)
      grep -Fqx "${path#"$t/git/ref/heads/"}" "$STUB/branches" 2>/dev/null || { echo 'HTTP 404' >&2; return 1; }
      echo '{"object":{"sha":"1111111111111111111111111111111111111111"}}' ;;
    "POST $t/git/refs") [[ $1 == ref=refs/heads/codex/hgl-ai-$VERSION ]] || stub_fail "$method" "$path" "$@"
      echo "${1#ref=refs/heads/}" >> "$STUB/branches" ;;
    "PUT $t/contents/Formula/hgl-ai.rb")
      [[ $2 == content=* && $3 == branch=codex/hgl-ai-$VERSION ]] || stub_fail "$method" "$path"
      printf '%s' "${2#content=}" | openssl base64 -d -A > "$STUB/tree/codex_hgl-ai-$VERSION" ;;
    "POST $t/pulls")
      jq -c '. + [{number: 7, state: "open", merged_at: null, head: {sha: "2222222222222222222222222222222222222222"}}]' \
        "$STUB/pulls" > "$STUB/pulls.new" && mv "$STUB/pulls.new" "$STUB/pulls"
      cp "$STUB/tree/codex_hgl-ai-$VERSION" "$STUB/tree/2222222222222222222222222222222222222222"
      echo '{"html_url":"https://github.example/example/homebrew-tap/pull/7"}' ;;
    *) stub_fail "$method" "$path" ;;
  esac
}
gh() {
  local method='' path='' accept='' query='' fields=()
  printf '%s\n' "$*" >> "$STUB/calls"
  if [[ $1 == attestation ]]; then
    local archive=$3 digest ref run
    [[ $# == 13 && $2 == verify && $4 == --bundle && $5 == "$archive.sigstore.json" &&
       $6 == --repo && $7 == "$GITHUB_REPOSITORY" && $8 == --cert-identity &&
       $9 == "$GITHUB_SERVER_URL/$GITHUB_REPOSITORY/.github/workflows/release.yml@$GITHUB_REF" &&
       ${10} == --source-ref && ${11} == "$GITHUB_REF" &&
       ${12} == --cert-oidc-issuer && ${13} == https://token.actions.githubusercontent.com ]] ||
      { stub_fail "$@"; return; }
    read -r digest ref run < "$5" || return 1
    [[ $digest == "$(sha "$archive")" && $ref == "$GITHUB_REF" && -n $run ]]
    return
  fi
  if [[ $1 == release ]]; then stub_release "${@:2}"; return; fi
  [[ $1 == api ]] || { stub_fail "$@"; return; }
  shift
  while (($#)); do
    case $1 in
      -X) method=$2; shift 2 ;;
      -H) accept=$2; shift 2 ;;
      -f | -F) fields+=("$2"); shift 2 ;;
      --jq) query=$2; shift 2 ;;
      --paginate) shift ;;
      *) path=$1; shift ;;
    esac
  done
  if [[ -z $method ]]; then
    if ((${#fields[@]})); then method=POST; else method=GET; fi
  fi
  # Each repository's calls carry its own token.
  if [[ $path == repos/$TAP_REPO/* ]]; then [[ $GH_TOKEN == tap-token ]] || { stub_fail "$path without the tap token"; return; }
  else [[ $GH_TOKEN == repo-token ]] || { stub_fail "$path without the repository token"; return; }; fi
  if [[ $method != GET && $path != graphql ]]; then printf '%s %s\n' "$method" "$path" >> "$STUB/log"; fi
  if [[ -n $query ]]; then
    stub_api "$method" "$path" "$accept" ${fields[@]+"${fields[@]}"} | jq -r "$query"
  else
    stub_api "$method" "$path" "$accept" ${fields[@]+"${fields[@]}"}
  fi
}
export -f gh stub_api stub_release stub_fail

passes=0
pass() { passes=$((passes + 1)); echo "PASS: $*"; }
die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
# run SCRIPT [EXPECTED_STATUS]: output in $out, unexpected calls fail the test.
run() {
  local status=0
  out=$(bash "ci/$1" 2>&1) || status=$?
  [[ ! -f $STUB/unexpected ]] || die "$1: $(cat "$STUB/unexpected")"
  [[ $status == "${2:-0}" ]] || die "$1 exited $status, expected ${2:-0}:"$'\n'"$out"
}
log_is() { [[ $(cat "$STUB/log") == "$1" ]] || die "mutations:"$'\n'"$(cat "$STUB/log")"$'\n'"expected:"$'\n'"$1"; }
has() { grep -Fq -- "$1" <<< "$out" || die "output lacks '$1':"$'\n'"$out"; }
plan_is() { [[ $(cat "$GITHUB_OUTPUT") == "published=$1"$'\n'"build=$2"$'\n'"build_run=$3" ]] || die "plan: $(cat "$GITHUB_OUTPUT")"; }
draft_with() { reset; put_release true; while (($#)); do put_asset "$1" "$2" ${3:+"$3"}; shift 3; done; }
published_all() {
  reset; put_release false
  local f
  for f in "${files[@]}"; do
    if [[ $f == "${files[5]}" ]]; then
      case ${1:-present} in
        missing) continue ;;
        empty) put_asset "$f" "$root/empty"; continue ;;
        starter) put_asset "$f" '' starter; continue ;;
      esac
    fi
    put_asset "$f" "$dist/$f"
  done
}
uploads() { local f; for f in "$@"; do echo "release upload $f"; done; }
# A run of this workflow at R on the tag: run ID [BUILD_CONCLUSION] [ARTIFACTS_EXPIRED]
add_run() {
  local runs
  runs=$(cat "$STUB/runs" 2>/dev/null || echo '{"workflow_runs":[]}')
  jq -c --argjson id "$1" --arg tag "${4:-$VERSION}" --arg sha "$RELEASE_COMMIT" \
    '.workflow_runs += [{id: $id, head_branch: $tag, head_sha: $sha, status: "completed"}]' <<< "$runs" > "$STUB/runs"
  jq -nc --arg c "${2:-success}" '{jobs: [{name: "plan", run_attempt: 1, conclusion: "success"},
    {name: "build x86_64-unknown-linux-musl", run_attempt: 1, conclusion: $c},
    {name: "build aarch64-apple-darwin", run_attempt: 1, conclusion: "success"},
    {name: "build aarch64-unknown-linux-musl", run_attempt: 1, conclusion: "success"}]}' > "$STUB/jobs-$1"
  jq -nc --argjson expired "${3:-false}" '{artifacts: [{name: "hgl-ai-x86_64-unknown-linux-musl", expired: $expired},
    {name: "hgl-ai-aarch64-apple-darwin", expired: $expired},
    {name: "hgl-ai-aarch64-unknown-linux-musl", expired: $expired}, {name: "homebrew-formula", expired: $expired}]}' > "$STUB/artifacts-$1"
}

## Static checks of the workflow.
# shellcheck disable=SC2016 # A literal workflow expression.
grep -Fqx '  group: release-${{ github.ref }}' .github/workflows/release.yml || die 'concurrency group is not the tag alone'
pass 'a run by push and one by hand for one tag share one concurrency group (the ref alone, no cancel)'
! grep -rn 'TAP_TOKEN' .github/workflows ci --exclude=test-release.sh || die 'TAP_TOKEN is still read'
pass 'TAP_TOKEN is not read by the workflow or its scripts'
awk '
  /^  [a-z]+:$/ { job = $1 }
  /id-token: write/ { if (job != "build:") exit 1; oidc++ }
  /attestations: write/ { if (job != "build:") exit 1; grants++ }
  /uses: actions\/attest@/ { if (job != "build:") exit 1; sign++ }
  /run: bash ci\/verify-release.sh/ { if (job != "verify:") exit 1; verify++ }
  END { if (oidc != 1 || grants != 1 || sign != 1 || verify != 1) exit 1 }
' .github/workflows/release.yml || die 'unexpected attestation job or permissions'
pass 'only build can attest and verify checks the downloaded build'
# The first checkout is that of `version`, which says what the commit is.
awk '
  /uses: actions\/checkout@/ { checkouts++ }
  /^ +ref: \$\{\{ needs.version.outputs.commit \}\}$/ { refs++ }
  /^  [a-z]+:$/ { job = $1 }
  job == "build:" && /^      HGL_AI_BUILD_COMMIT: \$\{\{ needs.version.outputs.commit \}\}$/ { stamp++ }
  END { if (checkouts < 2 || refs != checkouts - 1 || stamp != 1) exit 1 }
' .github/workflows/release.yml || die 'a job checks out or stamps another commit than the one of the version job'
pass 'each job after version checks out its commit, and build stamps it into the programs'

## The package (ci/release-package.sh) of a tree of small units, with the tools that build
## and look at a program stubbed. On the tar and codesign of macOS it proves nothing.
tree=$root/tree
stubs=$root/stubs
mkdir -p "$tree/ci" "$tree/contracts" "$stubs"
cp ci/release-package.sh ci/sha256.sh ci/unit-platforms.sh "$tree/ci/"
touch "$tree/LICENSE" "$tree/README.md"
unit() { mkdir -p "$tree/units/$1"; printf 'name = "%s"\n%s\n' "$1" "$2" > "$tree/units/$1/unit.toml"; }
stub() { printf '#!/usr/bin/env bash\nset -eu\n%s\n' "$2" > "$stubs/$1"; chmod +x "$stubs/$1"; }
units() {
  rm -rf "$tree/units"
  unit cli 'platforms = ["linux-x86_64", "macos-arm64"]'
}
# shellcheck disable=SC2016 # The stubs expand these.
{
  stub cargo 'if [[ $1 == metadata ]]; then echo "{\"packages\": [{\"version\": \"$VERSION\"}]}"; exit; fi
while [[ $1 != --manifest-path ]]; do shift; done
unit=${2#units/}; program=$STUB_BUILT/hgl-ai-${unit%/Cargo.toml}
mkdir -p "$STUB_BUILT"
cat > "$program" <<"END"
#!/usr/bin/env bash
case $1 in
  --version) echo "hgl-ai $VERSION (${HGL_AI_BUILD_COMMIT:0:12})"; exit "${STUB_STATUS:-0}" ;;
  help) echo "[\"checks\", \"install\", \"tree\", \"bridge\"]" ;;
esac
END
chmod +x "$program"
jq -nc --arg p "$program" "{reason: \"compiler-artifact\", executable: \$p}"'
  stub codesign ''
  stub lipo 'echo arm64'
  stub tar '[[ $1 != -c* || ${COPYFILE_DISABLE:-} == 1 ]] || { echo "tar keeps the attributes" >&2; exit 1; }
PATH=${PATH#*:} exec tar "$@"'
}
# package STATUS [VARIABLE=VALUE...]: the units of the archive in $packed, the output in $out.
package() {
  local want=$1 status=0
  shift
  rm -rf "$tree/dist"
  out=$(env STUB_BUILT="$root/built" HGL_AI_BUILD_COMMIT="$RELEASE_COMMIT" DIST_DIR="$tree/dist" \
    PATH="$stubs:$PATH" "$@" sh "$tree/ci/release-package.sh" $darwin 2>&1) || status=$?
  [[ $status == "$want" ]] || die "release-package.sh exited $status, expected $want:"$'\n'"$out"
  [[ $want == 0 ]] || { [[ -z $(find "$tree/dist" -name '*.tar.gz*') ]] || die 'a failed run left an archive'; return 0; }
  packed=$(tar -tzf "$tree/dist/hgl-ai-$VERSION-$darwin.tar.gz" | sed -n 's|.*/units/\([a-z]*\)/unit.toml$|\1|p' | sort | paste -sd' ' -)
}
units
unit tree $'# "platforms" of a worker\nplatforms = [ # where it runs\n  "linux-x86_64",\n  "macos-arm64", # the Macs\n]'
unit hub $'platforms = ["linux-x86_64", "linux-arm64"] # not "macos-arm64"\n# Workers on "macos-arm64" reach it.\nprovides = ["a"]'
unit late $'platforms = [\n  "linux-x86_64",\n  # "macos-arm64",\n]\n[service]\nplatforms = ["macos-arm64"]'
package 0
[[ $packed == 'cli tree' ]] || die "the package holds the units: $packed"
pass 'a unit is packed for the platforms of its list alone: no comment, later line or table counts'
for bad in 'job = "none"' 'platforms = ["macos-arm64"' 'platforms = "macos-arm64"' $'[service]\nplatforms = ["macos-arm64"]'; do
  units; unit tree "$bad"
  package 1
  has 'cannot read the platforms of units/tree/unit.toml'
done
units; unit tree ''; rm "$tree/units/tree/unit.toml"; ln -s gone "$tree/units/tree/unit.toml"
package 1
has 'cannot read the platforms of units/tree/unit.toml'
pass 'a manifest that cannot be read, or whose list cannot, stops the package'
units
package 1 STUB_STATUS=3
has '--version failed'
pass 'a front that prints its version and fails stops the package'

## A host without sha256sum: a PATH with the tools that tap-formula.sh uses, and shasum.
mkdir "$root/mac"
for tool in bash cat cut dirname grep sed sort; do ln -s "$(type -P $tool)" "$root/mac/$tool"; done
sum=$(type -P sha256sum || type -P shasum)
stub shasum '[[ "$1 $2" == "-a 256" ]] || exit 1
case '"$sum"' in *sha256sum) shift 2 ;; esac
exec '"$sum"' "$@"'
sed "1s|.*|#!$(type -P bash)|" "$stubs/shasum" > "$root/mac/shasum"
rm "$stubs/shasum"
chmod +x "$root/mac/shasum"

## Verification, including adoption of a run on a same-named branch.
reset
bundles "refs/heads/$VERSION" 401
GITHUB_REF="refs/heads/$VERSION" run verify-release.sh
[[ $(grep -c '^attestation verify ' "$STUB/calls") == 3 ]] || die 'did not verify every target'
pass 'a manual branch build verifies against its branch'
reset
BUILD_RUN=401 run verify-release.sh 1
has "Adopted run 401"
has "delete that run's build artifacts and re-run all jobs"
[[ ! -s $GITHUB_OUTPUT ]] || die 'verified a branch bundle on the tag'
pass 'a branch named like the tag cannot supply a tag build, and the error explains recovery'

reset
bundles "$GITHUB_REF" 401
cp "$dist/${files[1]}" "$dist/${files[4]}"
run verify-release.sh 1
has "Checksum verification failed for ${files[3]}"
(cd "$dist" && sha256 "${files[3]}" > "${files[4]}")
pass 'a sidecar naming another valid archive cannot verify this one'
cp "$dist/${files[2]}" "$dist/${files[5]}"
BUILD_RUN=401 run verify-release.sh 1
has "Build provenance verification failed for ${files[3]}"
pass 'verification rejects a bundle for the other archive'
rm "$dist/${files[5]}"
for condition in missing empty; do
  if [[ $condition == empty ]]; then : > "$dist/${files[5]}"; fi
  BUILD_RUN=401 run verify-release.sh 1
  has "Missing or empty ${files[5]}"
  has 'Adopted run 401'
  pass "verification refuses the last target when its bundle is $condition"
done
bundles "$GITHUB_REF" 401
BUILD_RUN=401 run verify-release.sh
VERIFIED_MANIFEST=$(sed '1d;$d' "$GITHUB_OUTPUT")
export VERIFIED_MANIFEST
[[ $VERIFIED_MANIFEST == "$(cd "$dist" && sha256 "${files[@]}")" ]] || die 'wrong verified files'
pass 'a tag verifies all three files per target from the adopted run'

## Publish (ci/publish-release.sh): the preflight changes nothing unless all passes.
reset
bundles "$GITHUB_REF" 500
run publish-release.sh 1
has 'Release files differ from the verified build'
[[ ! -s $STUB/calls ]] || die 'changed download reached publication'
pass 'a different bundle on the second download stops publication'
bundles "$GITHUB_REF" 401

# Exercise every publication state with a missing, empty and intact local bundle.
publish() {
  local file="$dist/${files[5]}" condition
  mv "$file" "$root/saved"
  for condition in missing empty; do
    if [[ $condition == empty ]]; then : > "$file"; fi
    cp "$STUB/calls" "$root/before-calls"
    run publish-release.sh 1
    has 'Missing or empty attestation bundle'
    cmp -s "$root/before-calls" "$STUB/calls" || die 'incomplete build reached publication'
    pass "publication stops before any GitHub call when the bundle is $condition (line ${BASH_LINENO[0]})"
  done
  mv "$root/saved" "$file"
  run publish-release.sh "$@"
}

published_all missing
put_release true
add_run 401
run release-plan.sh
plan_is false false 401
publish
log_is "release upload ${files[5]}
release edit --draft=false"
cmp -s "$STUB/blobs/108" "$dist/${files[5]}" || die 'lost the adopted bundle'
pass 'a draft with archives and sidecars is finished with just the missing bundle from run 401'

published_all empty
put_release true
publish 1
has "Release asset ${files[5]} differs"
log_is ''
pass 'an empty uploaded bundle conflicts and leaves the draft untouched'

reset
publish
log_is "release create
$(uploads "${files[@]}")
release edit --draft=false"
pass 'a tag with no release: the run publishes every asset once'

draft_with "${files[0]}" "$dist/${files[0]}" '' "${files[1]}" '' starter
publish
log_is "DELETE repos/$GITHUB_REPOSITORY/releases/assets/101
$(uploads "${files[@]:1}")
release edit --draft=false"
pass 'a draft holding only the first archive (and a starter) is finished: starter replaced, only missing ones uploaded'
: > "$STUB/log"
publish
log_is ''
has 'nothing to change'
pass 'a re-run of the finished release changes nothing'

draft_with "${files[0]}" "$root/other" ''
cp "$STUB/assets" "$root/before"
publish 1
has "::error::Release asset ${files[0]} differs from the verified package."
log_is ''
cmp -s "$STUB/assets" "$root/before" || die 'assets changed'
pass 'a draft with a conflicting digest fails, alerts and is unchanged'

draft_with "${files[1]}" "$root/other" ''
publish 1
has "::error::Release asset ${files[1]} differs"
log_is ''
pass 'a draft with a conflicting sidecar and a missing archive fails before the archive is uploaded'

draft_with "${files[0]}" '' starter "${files[1]}" "$root/other" ''
cp "$STUB/assets" "$root/before"
publish 1
has "::error::Release asset ${files[1]} differs"
log_is ''
cmp -s "$STUB/assets" "$root/before" || die 'assets changed'
pass 'a draft with a starter and a conflicting sidecar: the preflight fails and both are untouched'

published_all
publish
log_is ''
pass 'a run on a published release with the verified assets ends green and changes nothing'

reset; put_release false
publish 1
[[ $out == "::error::Release $VERSION is published with no assets. Run the command below to delete the release and keep the tag, then re-run the failed jobs.
gh release delete $VERSION --yes --repo $GITHUB_REPOSITORY" ]] || die "$out"
pass 'an empty published release prints the tag-preserving recovery command'

reset; put_release false; put_asset other.tar.gz "$root/other"
publish 1
has "::error::Published release $VERSION lacks"
log_is ''
pass 'a published release lacking the verified assets fails and changes nothing'

reset; echo 89abcdef0123456789abcdef0123456789abcdef > "$STUB/tag"
publish 1
has 'no longer points to the verified commit'
log_is ''
pass 'a tag moved off R publishes nothing'

## Plan (ci/release-plan.sh).
published_all
run release-plan.sh
plan_is true false ''
log_is ''
pass 'a published release whose assets match their sidecars: build and publish are skipped as done'

for condition in missing empty starter; do
  published_all "$condition"
  add_run 401
  run release-plan.sh
  plan_is false false 401
  publish 1
  has "${files[5]}"
  log_is ''
  pass "published release remains incomplete and unchanged when the bundle is $condition"
done

for condition in present missing empty; do
  published_all "$condition"
  cp "$root/other" "$STUB/blobs/101"
  run release-plan.sh 1
  has "::error::Release $VERSION holds $(jq length "$STUB/assets") assets"
  log_is ''
  pass "a mismatched archive and sidecar with bundle $condition and no build run fails"
done

draft_with "${files[0]}" "$dist/${files[0]}" ''
add_run 398 success true
add_run 399 failure
add_run 401
add_run 402
add_run 397 success false "$VERSION-other"
run release-plan.sh
plan_is false false 401
log_is ''
pass 'a draft holding the first archive, resumed: the earliest earlier run with a successful build and live artifacts is the build run'

draft_with "${files[0]}" "$dist/${files[0]}" ''
add_run 401 success true
run release-plan.sh 1
has "::error::Release $VERSION holds 1 assets"
[[ ! -s $GITHUB_OUTPUT ]] || die 'plan output written'
pass "with the build run's artifacts gone and the draft not empty, the run fails and builds nothing"

reset; put_release true
run release-plan.sh
plan_is false true ''
reset
run release-plan.sh
plan_is false true ''
pass 'no build run and an empty or absent draft: the run builds'

reset
GITHUB_EVENT_NAME=workflow_dispatch INTENT_ID=intent-1 INTENT_COMMIT=$RELEASE_COMMIT run release-plan.sh
plan_is false true ''
add_run 500
rm "$GITHUB_OUTPUT"
GITHUB_RUN_ID=501 GITHUB_EVENT_NAME=workflow_dispatch INTENT_ID=intent-1 INTENT_COMMIT=$RELEASE_COMMIT run release-plan.sh
plan_is false false 500
pass 'two manual starts queued with no build run recorded: the first builds, the second adopts its build'

reset
GITHUB_RUN_ID=501 GITHUB_RUN_ATTEMPT=2 run release-plan.sh
plan_is false true ''
add_run 501; rm "$GITHUB_OUTPUT"
GITHUB_RUN_ID=501 GITHUB_RUN_ATTEMPT=2 run release-plan.sh
plan_is false false 501
pass "a re-run of every job adopts the build of the run's earlier attempt"

refuse() {
  reset
  GITHUB_EVENT_NAME=workflow_dispatch INTENT_ID=$1 INTENT_COMMIT=$2 run release-plan.sh 1
  has "$3"
  [[ ! -s $STUB/calls && ! -s $GITHUB_OUTPUT ]] || die 'a refused start called GitHub or planned'
}
refuse intent-1 89abcdef0123456789abcdef0123456789abcdef \
  "::error::Tag $VERSION is at $RELEASE_COMMIT, not at the intent's release commit 89abcdef0123456789abcdef0123456789abcdef; publishing nothing."
refuse intent-1 '' '::error::A manual start on a tag needs the full release commit'
refuse intent-1 0123456 '::error::A manual start on a tag needs the full release commit'
refuse '' "$RELEASE_COMMIT" '::error::A manual start on a tag needs the publication intent id'
pass 'a manual start for a tag whose commit is not R (or without R or the intent) refuses and publishes nothing'

reset
GITHUB_REF_TYPE=branch GITHUB_REF_NAME=main GITHUB_EVENT_NAME=workflow_dispatch run release-plan.sh
plan_is false true ''
[[ ! -s $STUB/calls ]] || die 'a branch run called GitHub'
pass 'a manual start on a branch builds and verifies without asking GitHub'

## Tap (ci/release-tap.sh): run from the tagged checkout.
tap_ready() {
  published_all "$tap_bundle"
  put_asset "$bottle_name" "$root/bottle"
}
rendered() {
  bash ci/tap-formula.sh formula --version "$VERSION" --checksums "$dist" --repo "$GITHUB_REPOSITORY" --out "$1"
}
# stanza FILE DIGEST [ROOT_URL [EXTRA_LINE]]: the formula as the bottle run leaves it.
stanza() {
  local url=${3:-https://github.com/$GITHUB_REPOSITORY/releases/download/$VERSION}
  rendered "$1.plain"
  awk -v url="$url" -v sum="$2" -v extra="${4:-}" '{ print } /^  license/ {
    print "\n  bottle do"; if (extra != "") print extra
    print "    root_url \"" url "\""
    print "    sha256 cellar: :any_skip_relocation, arm64_tahoe: \"" sum "\"\n  end" }' "$1.plain" > "$1"
}
# pr NUMBER MERGED(true|false) HEAD_FILE FIRST_FILE [MERGE_FILE]
pr() {
  local head=3333333333333333333333333333333333333333 first=4444444444444444444444444444444444444444
  local merge=5555555555555555555555555555555555555555
  cp "$3" "$STUB/tree/$head"; cp "$4" "$STUB/tree/$first"; cp "${5:-$3}" "$STUB/tree/$merge"
  jq -c --argjson n "$1" --argjson merged "$2" --arg head $head --arg merge $merge \
    '. + [{number: $n, state: (if $merged then "closed" else "open" end), merged_at: (if $merged then "2026-12-01T00:00:00Z" else null end),
      head: {sha: $head}, merge_commit_sha: $merge}]' "$STUB/pulls" > "$STUB/pulls.new"
  mv "$STUB/pulls.new" "$STUB/pulls"
  jq -nc --arg first $first --arg head $head '[{sha: $first}, {sha: $head}]' > "$STUB/commits-$1"
}
t=repos/$TAP_REPO
rendered "$root/exact.rb"
stanza "$root/stanza.rb" "$(sha "$root/bottle")"
stanza "$root/bad-stanza.rb" "$(sha "$root/other")"
for want in "url \"https://github.com/$GITHUB_REPOSITORY/releases/download/$VERSION/hgl-ai-$VERSION-$arm.tar.gz\"" \
  "sha256 \"$(sha "$dist/hgl-ai-$VERSION-$arm.tar.gz")\""; do
  grep -Fq "$want" "$root/exact.rb" || die "the formula lacks $want"
done
! grep -Fq '{{' "$root/exact.rb" || die 'the formula holds a placeholder'
pass 'the formula names each archive and its published digest'
check() { bash ci/tap-formula.sh check --rendered "$root/exact.rb" --found "$1" --bottle "$root/bottle" 2>/dev/null; }
[[ $(check "$root/stanza.rb") == stanza ]] || die 'the stanza does not verify'
[[ $(PATH=$root/mac check "$root/stanza.rb") == stanza ]] || die 'the stanza does not verify with shasum'
pass 'a host with shasum and no sha256sum verifies the stanza'
cp "$dist/${files[4]}" "$root/sidecar"
sed "s|$darwin|$musl|" "$root/sidecar" > "$dist/${files[4]}"
! wrong=$(rendered "$root/x" 2>&1) || die 'a sidecar of another archive is taken'
[[ $wrong == *"${files[3]}.sha256 is of '${files[0]}'"* ]] || die "$wrong"
sed 's|  | *|' "$root/sidecar" > "$dist/${files[4]}"
rendered "$root/x"
cp "$root/sidecar" "$dist/${files[4]}"
pass 'the formula takes a digest from a sidecar that names its archive alone'
stanza "$root/other.rb" "$(sha "$root/bottle")" 'https://github.com/other-example/hgl-ai/releases/download/2026.11.1'
stanza "$root/extra.rb" "$(sha "$root/bottle")" '' '    extra_call'
sed 's/^    sha256 cellar/    # sha256 cellar/' "$root/stanza.rb" > "$root/comment.rb"
for bad in other extra comment; do ! check "$root/$bad.rb" >/dev/null || die "$bad.rb passed"; done
for version in latest v2026.11.1 2026.13.1 2026.11.0 2026.11.01; do
  ! bash ci/tap-formula.sh formula --version "$version" --checksums "$dist" --repo o/r --out "$root/x" 2>/dev/null ||
    die "$version passed"
done
pass 'a stanza with another source, a further line or its digest in a comment does not verify, nor does another version form'
{ cat "$root/exact.rb"; echo '  # edited'; } > "$root/edited.rb"
{ echo 'formula changed'; } > "$root/changed.rb"

for tap_bundle in present missing empty; do
echo "Tap checks with bundle $tap_bundle"
tap_ready
run release-tap.sh
log_is "POST $t/git/refs
PUT $t/contents/Formula/hgl-ai.rb
POST $t/pulls"
cmp -s "$STUB/tree/codex_hgl-ai-$VERSION" "$root/exact.rb" || die 'the opened formula is not the rendered one'
: > "$STUB/log"
run release-tap.sh
log_is ''
has 'opening none'
pass 'a run after publication with no tap pull request opens it once with the verified formula; a further run opens none'

tap_ready; pr 8 true "$root/exact.rb" "$root/exact.rb"
run release-tap.sh
log_is ''
has "Tap pull request #8: Formula/hgl-ai.rb at 5555555555555555555555555555555555555555 is valid (exact)"
pass 'with the tap pull request merged with the exact formula, a further run opens none'

tap_ready; pr 8 false "$root/stanza.rb" "$root/exact.rb"
run release-tap.sh
log_is ''
has 'is valid (stanza)'
tap_ready; pr 8 true "$root/stanza.rb" "$root/exact.rb"
run release-tap.sh
log_is ''
has "5555555555555555555555555555555555555555 is valid (stanza)"
pass 'after the bottle run pushed its verified stanza, open and again merged: green, opens none'

tap_ready; pr 8 false "$root/stanza.rb" "$root/changed.rb"
run release-tap.sh 1
has '::error::Tap pull request #8: the formula commit 4444444444444444444444444444444444444444 was changed.'
log_is ''
tap_ready; pr 8 false "$root/bad-stanza.rb" "$root/exact.rb"
run release-tap.sh 1
has '::error::Tap pull request #8: Formula/hgl-ai.rb at 3333333333333333333333333333333333333333 is neither'
tap_ready; pr 8 false "$root/edited.rb" "$root/exact.rb"
run release-tap.sh 1
has '::error::Tap pull request #8'
tap_ready; pr 8 true "$root/exact.rb" "$root/exact.rb" "$root/edited.rb"
run release-tap.sh 1
has '::error::Tap pull request #8: Formula/hgl-ai.rb at 5555555555555555555555555555555555555555 is neither'
log_is ''
pass 'a changed formula commit, a stanza that does not verify, and any other difference (head or merge commit) each fail and alert'

tap_ready; pr 8 false "$root/exact.rb" "$root/exact.rb"; pr 9 true "$root/exact.rb" "$root/exact.rb"
run release-tap.sh 1
has '::error::2 tap pull requests'
log_is ''
pass 'more than one tap pull request fails and alerts'
done

draft_with "${files[0]}" "$dist/${files[0]}" ''
run release-tap.sh 1
has "::error::Release $VERSION is not published."
log_is ''
pass 'the tap step needs the published release'

## The tap App token (ci/tap-app-token.sh), with `curl` stubbed.
openssl genrsa -out "$root/app.pem" 2048 2>/dev/null
openssl rsa -in "$root/app.pem" -pubout -out "$root/app.pub" 2>/dev/null
curl() {
  local method='' data='' url='' auth=''
  while (($#)); do
    case $1 in
      -X) method=$2; shift 2 ;;
      -H) if [[ $2 == @- ]]; then IFS= read -r auth; fi; shift 2 ;;
      --data) data=$2; shift 2 ;;
      -fsS) shift ;;
      *) url=$1; shift ;;
    esac
  done
  printf '%s %s %s\n' "$method" "$url" "$data" >> "$STUB/curl"
  printf '%s\n' "$auth" > "$STUB/auth"
  case "$method $url" in
    "GET $GITHUB_API_URL/repos/$TAP_REPO/installation") echo '{"id":42}' ;;
    "POST $GITHUB_API_URL/app/installations/42/access_tokens")
      jq -nc --arg repo "$TAP_REPO" --arg token "${STUB_TOKEN-}" '{token: $token, repositories: [{full_name: $repo}]}' ;;
    *) return 22 ;;
  esac
}
export -f curl
# stub_curl TOKEN: the installation token endpoint returns TOKEN.
stub_curl() { STUB_TOKEN=$1 export STUB_TOKEN; }
reset
stub_curl 'ghs_0123456789abcdefghij'
TAP_APP_ID=1234 TAP_APP_PRIVATE_KEY=$(cat "$root/app.pem") run tap-app-token.sh
[[ $(cat "$GITHUB_OUTPUT") == token=ghs_0123456789abcdefghij ]] || die "token output: $(cat "$GITHUB_OUTPUT")"
has '::add-mask::ghs_0123456789abcdefghij'
[[ $(cut -d' ' -f1,2 "$STUB/curl") == "GET $GITHUB_API_URL/repos/$TAP_REPO/installation
POST $GITHUB_API_URL/app/installations/42/access_tokens" ]] || die "curl: $(cat "$STUB/curl")"
jq -e '. == {repositories: ["homebrew-tap"], permissions: {contents: "write", pull_requests: "write"}}' \
  <<< "$(tail -1 "$STUB/curl" | cut -d' ' -f3-)" >/dev/null || die 'token request is not for the tap alone'
jwt=$(sed -n 's/^Authorization: Bearer //p' "$STUB/auth")
b64d() { local s; s=$(tr -- '-_' '+/' <<< "$1"); while ((${#s} % 4)); do s+='='; done; openssl base64 -d -A <<< "$s"; }
b64d "${jwt##*.}" > "$root/sig"
printf '%s' "${jwt%.*}" | openssl dgst -sha256 -verify "$root/app.pub" -signature "$root/sig" >/dev/null || die 'JWT signature'
jwt=${jwt#*.}
b64d "${jwt%%.*}" | jq -e '.iss == "1234" and .exp > .iat' >/dev/null || die 'JWT claims'
pass 'the tap token is minted by the App (RS256 JWT) for the tap alone with contents and pull requests write, and masked'

stateless="ghs_stateless.$(printf 'ab.%.0s' {1..90})9"
reset
stub_curl "$stateless"
TAP_APP_ID=1234 TAP_APP_PRIVATE_KEY=$(cat "$root/app.pem") run tap-app-token.sh
[[ $(cat "$GITHUB_OUTPUT") == "token=$stateless" ]] || die "token output: $(cat "$GITHUB_OUTPUT")"
has "::add-mask::$stateless"
pass 'a dotted stateless token past the classic bound is accepted, written and masked'

for bad in 'ghs_0123456789 abcdef' $'ghs_0123456789\nabcdefghij' ''; do
  reset
  stub_curl "$bad"
  TAP_APP_ID=1234 TAP_APP_PRIVATE_KEY=$(cat "$root/app.pem") run tap-app-token.sh 1
  grep -Fxq '::error::Unexpected installation token.' <<< "$out" || die "error line: $out"
  [[ -z $bad || $out != *"$bad"* ]] || die 'the rejected token was echoed'
  [[ ! -s $GITHUB_OUTPUT ]] || die 'a rejected token was written'
done
pass 'a token with whitespace, over several lines, or empty is rejected with no echo of it anywhere'
reset
TAP_APP_ID='' TAP_APP_PRIVATE_KEY=x run tap-app-token.sh 1
has 'Set the TAP_APP_ID repository variable'
pass 'without the App id the tap step fails with the fix'

echo "All $passes release checks passed."

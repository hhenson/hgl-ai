#!/usr/bin/env bash
# Mint an installation token of the App installed on the tap alone (design FORGE-12),
# restricted to the tap with contents and pull requests write, into $GITHUB_OUTPUT.
set -euo pipefail

fail() { echo "::error::$*"; exit 1; }
[[ ${TAP_APP_ID:-} =~ ^[0-9]+$ ]] || fail 'Set the TAP_APP_ID repository variable to the tap App id.'
[[ -n ${TAP_APP_PRIVATE_KEY:-} ]] || fail 'Set the TAP_APP_PRIVATE_KEY secret to the tap App private key.'
[[ $TAP_REPO =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || fail 'Malformed TAP_REPO.'
github=${GITHUB_API_URL:?Actions sets GITHUB_API_URL}
key=$(mktemp "${RUNNER_TEMP:-${TMPDIR:?}}/tap-app-key.XXXXXX")
trap 'rm -f "$key"' EXIT
printf '%s\n' "$TAP_APP_PRIVATE_KEY" > "$key"

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }
now=$(date +%s)
jwt="$(printf '{"alg":"RS256","typ":"JWT"}' | b64url).$(printf '{"iat":%d,"exp":%d,"iss":"%s"}' \
  $((now - 60)) $((now + 540)) "$TAP_APP_ID" | b64url)"
jwt="$jwt.$(printf '%s' "$jwt" | openssl dgst -sha256 -sign "$key" -binary | b64url)"
echo "::add-mask::$jwt"
# The JWT goes on stdin, not on the command line.
call() {
  local args=(-fsS -X "$1" -H @- -H 'Accept: application/vnd.github+json' -H 'X-GitHub-Api-Version: 2022-11-28')
  if [[ -n ${3:-} ]]; then args+=(--data "$3"); fi
  printf 'Authorization: Bearer %s\n' "$jwt" | curl "${args[@]}" "$github/$2"
}

installation=$(call GET "repos/$TAP_REPO/installation" | jq -r .id) ||
  fail "The tap App is not installed on $TAP_REPO."
[[ $installation =~ ^[0-9]+$ ]] || fail "Unexpected installation id for $TAP_REPO."
request=$(jq -nc --arg repo "${TAP_REPO#*/}" \
  '{repositories: [$repo], permissions: {contents: "write", pull_requests: "write"}}')
response=$(call POST "app/installations/$installation/access_tokens" "$request") ||
  fail "Cannot mint a token for $TAP_REPO."
token=$(jq -r '.token // empty' <<< "$response")
# GitHub's installation tokens: the classic ghs_ shape, or a longer dotted
# stateless one. Validate first, so a rejected value is never echoed; mask
# only one that passed.
[[ $token =~ ^[A-Za-z0-9_.-]{20,4096}$ ]] || fail 'Unexpected installation token.'
echo "::add-mask::$token"
jq -e --arg repo "$TAP_REPO" '[.repositories[].full_name] == [$repo]' <<< "$response" >/dev/null ||
  fail "The minted token does not cover $TAP_REPO alone."
printf 'token=%s\n' "$token" >> "$GITHUB_OUTPUT"

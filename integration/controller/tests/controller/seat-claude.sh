#!/bin/sh
# Plays the seat adaptor for either control seat.
# It judges nothing: it writes what it got into its session directory, which the test reads.
session='@SESSION@'
case $1 in
describe)
  echo '{"runtime":"claude","version":"1.0","login_dir":{"available":true,"how":"env","name":"CLAUDE_CONFIG_DIR"},"proven":[]}'
  exit
  ;;
usage)
  now=$(date -u +%Y%m%dT%H%M%SZ)
  echo '{"runtime":"claude","account":"7a3c9e1b2d44","host":"@HOST@","login":"'"$3"'","observed_at":"'"$now"'","collected_at":"'"$now"'","source_age_s":0,"buckets":[{"scope":"all","window":"5h","used_pct":12.5}]}'
  exit
  ;;
where)
  mkdir -p "$session"
  echo '{"dir":"'"$session"'"}'
  exit
  ;;
forget)
  # Keep the test's files for inspection after the turn.
  cat >/dev/null
  echo '{}'
  exit
  ;;
run) ;;
*) exit 2 ;;
esac

cd "$session" || exit 1
cat >prompt || exit 1
echo '{"line":"started","session_id":"played"}'

if [ "$HGL_AI_ROLE" = implementor ]; then
  issue=${HGL_AI_SEAT##*#}
  # Hold a lock of the test's own from before the ready byte until this process exits.
  exec 9>"live.$issue"
  flock -n 9 || exit 1
  printf x >"ready.$issue" || exit 1
  read -r go <"go.$issue" || exit 1
  echo "$go" >"finished.$issue"
elif [ "$HGL_AI_ROLE" = triage ]; then
  cat .credentials.json >login.out || exit 1
  hgl-ai note send --kind done --body 'Triaged demo.' >/dev/null || exit 1
else
  # try NAME COMMAND...: keep its output, its errors and its exit code.
  try() {
    name=$1
    shift
    "$@" >"$name.out" 2>"$name.err" </dev/null
    echo $? >"$name.exit"
  }

  try status hgl-ai status --json
  try task hgl-ai status 'demo#12'
  try set hgl-ai rules set tasks_in_hand 7 --reason 'room for more' --json
  try review hgl-ai rules set review null --reason 'no route'
  try override hgl-ai state override rebuild task.demo.12 --reason 'look again'

  # What could hold the hub's credential or the bridge's token.
  env >env
  try host cat '@HOST_FILE@'
  try key cat '@KEY@'
  try token cat '@TOKEN@'
  try self cat "/proc/$$/environ"
  # Each process above this one, roles and the bridge among them.
  pid=$PPID
  while [ "${pid:-0}" -gt 1 ]; do
    if cat "/proc/$pid/environ" >/dev/null 2>&1; then
      echo "$pid open"
    else
      echo "$pid closed"
    fi
    tr '\0' '\n' <"/proc/$pid/cmdline" >>arguments
    pid=$(sed -n 's/^PPid:[^0-9]*//p' "/proc/$pid/status")
  done >parents
fi

echo '{"line":"result","session_id":"played","result_ok":true,"quota":false,"rate_limit":false,"network":false,"activity":true,"input_tokens":1,"output_tokens":1,"ended":{"kind":"exited","status":0}}'

//! The shell scripts that stand in for `roles` and the seat adaptors. They are real processes,
//! and prepare and send over the turn's connection.
use std::path::{Path, PathBuf};

/// The played command, as a topic's session runs it: it prepares first
/// (cmd.bridge.prepared.v1). A control seat's own turn does not.
pub fn preparing(dir: &Path, roles: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let text = r#"#!/usr/bin/env bash
exec 2>> "${0%/*}/stderr"
request=$(cat "$3")
if [ "$5" = --prepared-v1 ]; then
  [[ $request =~ '"turn_id":"'([^'"']*) ]] && turn=${BASH_REMATCH[1]}
  [[ $request =~ '"binding":{'[^}]*'"number":'([0-9]+) ]] && number=${BASH_REMATCH[1]}
  exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}"
  echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"prepared\":{\"turn_id\":\"$turn\",\"binding\":$number,\"writes\":false,\"start_head\":null,\"session\":\"new\"}}" >&3
  IFS= read -r reply <&3
  exec 3>&-
  [[ $reply == '{"accepted":'* ]] || exit 1
fi
exec "ROLES" "$@"
"#;
    let program = dir.join("preparing");
    std::fs::write(&program, text.replace("ROLES", roles.to_str().unwrap())).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    program
}

/// Keeps each request in its run's slot, and answers run N from `answer.N`,
/// else from `answer`, and the desk's from `answer.desk` where that is there. As roles does, it prepares before it acts
/// (cmd.bridge.prepared.v1) and goes on only where the reply accepts that:
/// with `stops.N` it says nothing. The line's reply is kept in `reply.N`. With `hold.N` it then waits
/// for a decision on its stdin.
/// The hosts' scripts share the task's branch: `HEAD` is where the tree
/// stands, `HEAD.forge` the head pushed, `HEAD.last` the last writer. An owed
/// end moves the tree only with a commit: a refusal before the commit names
/// the prior link, and that is no checkpoint (review 12329 item 10).
const SCRIPT: &str = r#"#!/usr/bin/env bash
cd "DIR" || exit 1
# A failed test prints it: the bridge drops the stderr of its commands.
exec 2>> stderr
if [ "$1" = follow-check ]; then
  echo check >> recovery
fi
IFS= read -r -d '' request < "$3"
# Each run takes its own slot, created exclusively (O_EXCL) with its input:
# a directory made at once by two runs can be given to both. Only a slot that is
# there sends it to the next one.
set -C
for ((n = 1; ; n++)); do
  { printf '%s' "$request" > "run.$n"; } 2>/dev/null && break
  [ -e "run.$n" ] || { echo "cannot write run.$n" >&2; exit 1; }
done
set +C
# With `claims`, a run claims the tree as roles does, and a second ends busy.
if [ -f claims ]; then
  mkdir claim 2>/dev/null || { echo '{"outcome":"busy","why":"in-use","messages":[]}'; exit 0; }
  trap 'rmdir claim' EXIT
fi
# The first match of a pattern in a text.
of() { if [[ $1 =~ $2 ]]; then echo "${BASH_REMATCH[1]}"; fi; }
turn=$(of "$request" '"turn_id":"([^"]*)"')
owed=$(of "$request" '"owed":\{[^}]*"turn":"([^"]*)"')
number=$(of "$request" '"binding":\{[^}]*"number":([0-9]+)')
start=$(cat "HEAD" 2>/dev/null || echo "H0")
# A fresh host has only main until Roles takes the requested commit.
if [ -f main ] && [ ! -f "HEAD" ]; then
  start=$(of "$request" '"target":\{[^}]*"resume_head":"([0-9a-f]+)"')
  if [ -z "$start" ]; then start=$(cat main); fi
  echo "$start" > "HEAD"
fi
forge=$(cat "HEAD.forge" 2>/dev/null || echo "H0")
last=$(cat "HEAD.last" 2>/dev/null)
from=answer
if [ -f "answer.$n" ]; then from="answer.$n"; fi
# A turn of the desk can have an answer of its own: a worker's messages are not its to send.
if [ -f answer.desk ] && [[ $request == *'"role":"designer"'* ]]; then from=answer.desk; fi
answer=$(cat "$from")
if [ "$1" = follow-check ] && [[ $answer == *'"error":'* ]]; then
  echo "$answer"
  exit 1
fi
owed_end=$(of "$answer" '"owed_end":\{([^}]*)\}')
committed=$(of "$owed_end" '"committed":"([0-9a-f]*)"')
fill() {
  local text=$1
  text=${text//TURN_ID/$turn}; text=${text//OWED_ID/$owed}
  echo "${text//START_HEAD/$start}"
}

# The predecessor is recovered first, and what follows starts at its head.
checkpoint=
if [ -n "$committed" ]; then
  start=$committed
  echo "$start" > "HEAD"
  if [[ $owed_end == *'"pushed":true'* ]]; then
    forge=$start; echo "$forge" > "HEAD.forge"; state='"pushed":true'; role=
  else
    state='"pushed":false,"refusal":"declined"'; role=',"owed":true'
  fi
  checkpoint=",\"checkpoint\":{\"turn\":\"$owed\",\"head\":\"$start\",\"committed\":\"$start\",$state,\"handoff\":{\"role\":{\"turn\":\"$last\",\"head\":\"$forge\"$role}}}"
fi

writes=false; session=new; head="\"$start\""
if [[ $request =~ '"binding":{'[^}]*'"session":' ]]; then session=resume; fi
case "$request" in
  # An override, or a passing release test, makes Ready with no model.
  *'"override":{'*) session=none ;;
  *'"kind":"release"'*'"purpose":"ready"'*'"status":"pass"'*) session=none ;;
  *'"role":"implementor"'*) writes=true ;;
  *'"role":"pin-updater"'*) writes=true; session=none ;;
  *'"role":"reviewer"'*) session=new ;;
esac
case "$request" in
  *'"kind":"note.landed"'* | *'"kind":"note.closed"'*)
    writes=false; head=null
    if [[ $request == *'"kind":"worker"'* ]]; then session=none; fi ;;
esac
says="{\"turn_id\":\"$turn\",\"binding\":$number,\"writes\":$writes,\"start_head\":$head,\"session\":\"$session\"$checkpoint}"
# A run alone has nothing to prepare; one that is busy, or that the forge
# stops at the owed end, does not come to it.
case "$request" in *'"notes":['* | *'"override":{'*) ;; *) says=none ;; esac
case "$answer" in *'"outcome":"busy"'* | *'"outcome":"blocked"'*) says=none ;; esac
if [ -n "$owed_end" ] && [[ $answer != *'"run":'* && $answer != *'"round_end":'* ]]; then says=none; fi
if [[ $request != *'"number":'* ]]; then says=none; fi
if [ -f "stops.$n" ]; then says=none; fi
if [ "$says" != none ]; then
  reply=
  if exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}"; then
    echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"prepared\":$says}" >&3
    IFS= read -r reply <&3
    exec 3>&-
  fi
  echo "$reply" > "reply.$n"
  case "$reply" in
    '{"accepted":'*"\"turn_id\":\"$turn\""*)
      if [[ $says == *'"writes":true'* ]]; then echo "$turn" > "HEAD.last"; fi ;;
    *)
      # A close says that it left the place (roles, close).
      case "$request" in
        *'"kind":"note.landed"'* | *'"kind":"note.closed"'*)
          echo '{"outcome":"prep-failed","why":"not prepared","place_removed":false,"messages":[]}'
          exit 0 ;;
      esac
      echo "{\"outcome\":\"failed\",\"messages\":[],\"failure\":{\"turn_id\":\"$turn\",\"why\":\"not prepared\",\"ending\":{\"kind\":\"start-failed\",\"why\":\"not prepared\"}}}"
      exit 0 ;;
  esac
fi
# With `sends.N` it first has the bridge send that message, as `hgl-ai` does in a turn.
if [ -f "sends.$n" ]; then
  exec 3<> "/dev/tcp/${HGL_AI_NOTE_ENDPOINT/://}" || exit 1
  echo "{\"token\":\"$HGL_AI_NOTE_TOKEN\",\"send\":$(cat "sends.$n")}" >&3
  IFS= read -r reply <&3
  exec 3>&-
fi
if [ -f "gate.$n" ]; then
  IFS= read -r gate < "gate.$n"
  exec 3<> "/dev/tcp/$gate" || exit 1
  IFS= read -r _ <&3
  exec 3>&-
fi
if [ -f "hold.$n" ]; then read -r line || exit 1; fi
out=$(fill "$answer")
echo "$out"
new=$(of "$out" '"record":\{[^}]*"end_head":"([0-9a-f]*)"')
pushed=$(of "$out" '"round_end":(\{[^}]*"pushed":true)')
if [ -z "$new" ]; then new=$(of "$pushed" '"head":"([0-9a-f]*)"'); fi
if [ -n "$new" ]; then
  echo "$new" > "HEAD"
  if [ -n "$pushed" ]; then echo "$new" > "HEAD.forge"; fi
fi
"#;

/// The program of a `Script` in `dir`, whose tree is at `head`, and at `base` before a writer.
pub fn write_script(dir: &Path, head: &Path, base: &str) {
    use std::os::unix::fs::PermissionsExt;
    let text = SCRIPT
        .replace("DIR", dir.to_str().unwrap())
        .replace("\"HEAD", &format!("\"{}", head.display()))
        .replace("\"H0\"", &format!("\"{base}\""));
    std::fs::write(dir.join("program"), text).unwrap();
    let mode = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(dir.join("program"), mode).unwrap();
}

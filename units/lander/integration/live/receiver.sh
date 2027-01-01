#!/bin/sh
# The forge's receiver as the tests play it, by the contracts of #2962: a
# question gets one answer and is refused, and a landing is checked against
# the source branch, its visit and the forge's facts. Installed as pre-receive.
# It reads no hub: it checks neither the work behind a gate nor any later event.
# Files beside it: `id`, its identity; `facts`, the digest of the forge's facts;
# `refuse`, a hub refusal for the next landing (its NONCE is filled in); `hang-up`
# ends the next landing with no reason; while `no-fence` is there, no mark is taken
# without a landing; `attempts` keeps what each landing stated, and `questions` the pull
# request of each question about one; `moves` leaves the next of those without an answer;
# `ahead` keeps each move of the staged bases and their fence, and each line of `no-ahead`
# refuses one push of a base; while `no-drop` is there, none is deleted;
# `on-identity` is run at each question that is about none, before its answer;
# `unit-trains` says `on` or `off` as the forge's own list of unit trains would for this repository;
# `source-moved` holds the UTC second of the last source move for a newer receiver.
here=$(dirname "$0")
zero=0000000000000000000000000000000000000000
id=$(cat "$here/id")
at() { git rev-parse --verify --quiet "$1" || echo none; }
source_of() {
  if [ "$1" = 34 ]; then at refs/heads/author; else at "refs/pull/$1/head"; fi
}
# The newest move of a pull request's branch. The tests count moves with a ref.
visit() { printf '%s%024d' "$(at refs/test/visit)" "$1"; }
nonce=
refuse() {
  printf 'hgl-refused {"nonce":"%s","reason":"%s"}\n' "$nonce" "$1" >&2
  exit 1
}
field() {
  printf '%s\n' "$text" | sed -n "s/^.*\"$1\":\"\{0,1\}\([^\",}]*\).*\$/\1/p"
}
count=0 main= mark= probe= base= gone= moved=
while read -r old new name; do
  count=$((count + 1))
  case $name in
    refs/heads/main) main=$new main_old=$old ;;
    refs/lander/mark) mark=$new mark_old=$old ;;
    refs/lander/probe/*) probe=$old ;;
    refs/landing/ahead/*) if [ "$new" = "$zero" ]; then gone=$old; else base=$new; fi ;;
  esac
  # Those of one push are on one line.
  case $name in
    refs/landing/ahead*) moved="$moved $old $new $name" ;;
  esac
done
[ -z "$moved" ] || echo "$moved" >>"$here/ahead"
if [ -n "$base" ] && [ -s "$here/no-ahead" ]; then
  sed '1d' "$here/no-ahead" >"$here/no-ahead.next" &&
    mv "$here/no-ahead.next" "$here/no-ahead"
  echo "no staged base is taken" >&2
  exit 1
fi
if [ -n "$gone" ] && [ -e "$here/no-drop" ]; then
  echo "no staged base is deleted" >&2
  exit 1
fi
if [ -n "$probe" ]; then
  [ "$count$probe" = "1$zero" ] || refuse "one new question a push"
  pr=
  i=0
  while [ "$i" -lt "${GIT_PUSH_OPTION_COUNT:-0}" ]; do
    eval "option=\$GIT_PUSH_OPTION_$i"
    case $option in hgl-pr=*) pr=${option#hgl-pr=} ;; esac
    i=$((i + 1))
  done
  source=
  if [ -n "$pr" ]; then
    echo "$pr" >>"$here/questions"
    # As the receiver says it: only a refusal of a push has a line of its own.
    if [ -e "$here/missing-base" ] || [ -e "$here/missing-base-once-$pr" ]; then
      rm -f "$here/missing-base-once-$pr"
      echo "Error: the forge has no repository 1" >&2
      exit 1
    fi
    if [ -e "$here/missing-fork-$pr" ]; then
      echo "Error: the forge has no repository 7" >&2
      exit 1
    fi
    if [ -e "$here/moves" ] || [ -e "$here/moves-$pr" ]; then
      rm -f "$here/moves" "$here/moves-$pr"
      echo "Error: the source branch still moves: ask again" >&2
      exit 1
    fi
    if [ -e "$here/retargeted-$pr" ]; then
      echo "Error: pull request $pr is not open onto main" >&2
      exit 1
    fi
    head=$(source_of "$pr")
    if [ "$head" = none ]; then
      printf 'Error: the source branch refs/heads/pr-%s is gone\n\nCaused by:\n' "$pr" >&2
      echo "    git failed: fatal: Needed a single revision" >&2
      exit 1
    fi
    move_time=
    if [ -s "$here/source-moved" ]; then
      move_time=",\"moved\":\"$(cat "$here/source-moved")\""
    fi
    source=",\"source\":{\"pr\":$pr,\"head\":\"$head\",\"visit\":\"$(visit "$pr")\",\"facts\":\"$(cat "$here/facts")\"$move_time}"
  fi
  if [ -z "$pr" ] && [ -e "$here/on-identity" ]; then . "$here/on-identity"; fi
  printf 'hgl-receiver {"receiver":"%s"%s}\n' "$id" "$source" >&2
  exit 1
fi
[ -n "$mark" ] || exit 0
text=$(git show --no-patch --format=%B "$mark" -- | sed -n 3p)
nonce=$(field nonce)
[ "$(git show --no-patch --format=%s "$mark" --)" = "lander mark" ] || refuse "no attempt"
version=$(field v)
case $version in 1 | 2 | 4 | 5 | 6 | 7 | 9) ;; *) refuse "an unknown version" ;; esac
[ "$(field receiver)" = "$id" ] || refuse "the attempt names another receiver"
previous=$(git rev-list --no-walk --parents "$mark" -- | cut -d' ' -f2- -s)
[ "${previous:-$zero}" = "$mark_old" ] || refuse "the mark does not follow the previous one"
if [ -z "$main" ]; then
  [ "$version" = 1 ] || refuse "v$version without main"
  [ -z "$(field pr)" ] || refuse "a landing without main"
  [ ! -e "$here/no-fence" ] || refuse "no mark is taken"
  exit 0
fi
printf '%s\n' "$text" >>"$here/attempts"
if [ -e "$here/hang-up" ]; then
  rm "$here/hang-up"
  kill -9 "$PPID"
  exit 1
fi
if [ -e "$here/refuse" ]; then
  sed "s/NONCE/$nonce/" "$here/refuse" >&2
  rm "$here/refuse"
  exit 1
fi
# Strip each nested judgement before reading the member fields with
# the v2 fixture. Keep the original JSON in attempts for the Rust checks.
if [ "$version" = 5 ]; then
  text=$(printf '%s\n' "$text" | awk '
    {
      while (match($0, /"judged":\{/)) {
        printf "%s", substr($0,1,RSTART-1)
        depth=1
        quoted=0
        for(i=RSTART+RLENGTH;i<=length($0);i++) {
          c=substr($0,i,1)
          if (quoted && c=="\\") {i++; continue}
          if (c=="\"") quoted=!quoted
          if (!quoted && c=="{") depth++
          if (!quoted && c=="}" && --depth==0) break
        }
        $0=substr($0,i+2)
      }
      print
    }')
fi
by=$(field by)
case $by in rules | override) ;; *) refuse "neither by the rules nor an override" ;; esac
if [ -e "$here/unit-trains" ] && [ "$by" = rules ]; then
  case $(cat "$here/unit-trains")$version$(field mode) in
    on4 | on7units | off1 | off2 | off6 | off7repository | off9repository) ;;
    on*) refuse "unit train evidence is required" ;;
    *) refuse "unit train admission is not enabled" ;;
  esac
fi
[ "$(field base)" = "$main_old" ] || refuse "main is not at the attempt's base"
case $version in
  6 | 7 | 9) [ -n "$(field repo)" ] && [ -n "$(field issue)" ] || refuse "a scoped mark without its scope" ;;
esac
if [ "$version" != 1 ] && [ "$version" != 6 ]; then
  mode=$(field mode)
  [ "$count" = 2 ] && [ "$by" = rules ] || refuse "expected one rules push"
  [ "$(field tip)" = "$main" ] && [ "$(field tree)" = "$(at "$main^{tree}")" ] ||
    refuse "the gate names another tip"
  # The fixture receives compact JSON. Only issues (numbers) nest in a member.
  members=$(printf '%s\n' "$text" | sed 's/^.*"members":\[//;s/}\].*$//')
  parent=$main_old
  n=0
  for text in $(printf '%s\n' "$members" | awk -F '},[{]' '{for(i=1;i<=NF;i++)print $i}'); do
    pr=$(field pr)
    merge=$(field merge)
    [ "$(git rev-list --no-walk --parents "$merge" --)" = "$merge $parent $(field head)" ] ||
      refuse "wrong train parents"
    [ "$(field head)" = "$(source_of "$pr")" ] || refuse "a train source moved"
    [ "$(field visit)" = "$(visit "$pr")" ] || refuse "a train visit changed"
    [ "$(field facts)" = "$(cat "$here/facts")" ] || refuse "train facts changed"
    parent=$merge
    n=$((n + 1))
  done
  # v4, v5 and the units of v7 cover a train of one, and v9 covers nothing else.
  [ "$version" != 9 ] || [ "$n$mode" = 1repository ] || refuse "expected one member"
  [ "$n" -gt 1 ] || [ "$version" = 9 ] || [ "$version" = 4 ] || [ "$version" = 5 ] || [ "$mode" = units ] ||
    refuse "incomplete train"
  [ "$parent" = "$main" ] || refuse "incomplete train"
  exit 0
fi
[ "$(git rev-list --no-walk --parents "$main" --)" = "$main $main_old $(field head)" ] ||
  refuse "the merge does not join base and head"
[ "$(field head)" = "$(source_of "$(field pr)")" ] || refuse "the source branch moved"
[ "$(field visit)" = "$(visit "$(field pr)")" ] || refuse "the source branch is at another visit"
# An override states no evidence.
[ "$by" = override ] || [ "$(field facts)" = "$(cat "$here/facts")" ] || refuse "the forge's facts changed"

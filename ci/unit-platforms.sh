# shellcheck shell=sh
# Sourced by ci/release-package.sh, ci/v3-nightly.sh and ci/v3-gate.sh. `platforms FILE` prints the
# `platforms` of a unit.toml, one on a line. No program that is there before the build
# prints them. This reads a list of plain strings and refuses every other form.
platforms() {
  awk '
    function bad(why) { print FILENAME ": platforms: " why > "/dev/stderr"; failed = 1; exit 1 }
    { sub(/#.*/, "") }
    /^[ \t]*\[/ && !list { exit }
    /^[ \t]*platforms[ \t]*=/ && !list { list = 1; sub(/^[^=]*=/, "") }
    list { text = text $0; if (/\]/) { done = 1; exit } }
    END {
      if (failed) exit 1
      if (!done) bad("no list that ends")
      gsub(/[ \t\r]/, "", text)
      sub(/,\]$/, "]", text)
      if (text !~ /^\["[a-z0-9_-]+"(,"[a-z0-9_-]+")*\]$/) bad("not a list of plain strings")
      gsub(/[]["]/, "", text)
      gsub(/,/, "\n", text)
      print text
    }' "$1"
}

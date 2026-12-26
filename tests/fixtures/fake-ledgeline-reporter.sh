#!/bin/sh
# Stands in for ledgeline-reporter in the tests of src/report_update/.
# The first line of the note it is given names the behaviour to imitate.
# The messages are the real tool's (0.5.0).

note=$2
name=${note##*/}
base=${note%.md}
read -r case <"$note"
echo run >>"$base.runs"

updated() { echo "books/$name: updated (report, 1 image written)"; }
changed() {
  echo "error: books/$name: $note changed on disk while its snapshots were made; it was not written, try again" >&2
  exit 1
}
# About a megabyte, without a program of its own.
flood() {
  line=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
  i=0
  while [ $i -lt 10000 ]; do
    echo $line
    i=$((i + 1))
  done
}

case $case in
  updated) updated ;;
  unchanged) echo "books/$name: unchanged" ;;
  partly)
    updated
    echo "error: books/$name:9: net: no such account" >&2
    echo "note: books/$name: failed blocks were embedded as cautions" >&2
    exit 1
    ;;
  failed)
    echo "error: books/$name: no journal; nothing written" >&2
    exit 1
    ;;
  crashed) kill -9 $$ ;;
  changed) changed ;;
  changed-once)
    [ "$(grep -c run "$base.runs")" = 1 ] && changed
    updated
    ;;
  arguments)
    input=none
    read -r line && input=$line
    printf '%s\n' "$#" "$@" "input: $input" >"$base.log"
    updated
    ;;
  flood)
    updated
    flood
    flood >&2
    ;;
  endless)
    sleep 600 &
    echo $! >"$base.child"
    wait
    ;;
  leftover)
    sleep 600 &
    updated
    ;;
esac

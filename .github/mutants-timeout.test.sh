#!/usr/bin/env bash
# What mutants-timeout.sh has to get right, as a table. Why it exists is at the
# top of the script itself.
#
# The outcomes are written in the shape cargo-mutants serializes them:
# `LabOutcome` with its `outcomes`, each a scenario with `phase_results`, each
# a phase named "Build" or "Test", a `duration` in seconds, and a
# `process_status` of "Success", {"Failure": n} or "Timeout"
# (src/outcome.rs and src/process.rs in sourcefrog/cargo-mutants).
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
script="$here/mutants-timeout.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

# check CODE WANT WHAT -- ARGS...: the script exits CODE, and its output holds
# WANT.
check() {
  local code=$1 want=$2 what=$3
  shift 4
  local out got
  out=$("$script" "$@" 2>&1)
  got=$?
  if [ "$got" -ne "$code" ] || [[ "$out" != *"$want"* ]]; then
    echo "FAIL: $what"
    echo "  expected exit $code and output holding '$want'"
    echo "  got exit $got: $out"
    failures=$((failures + 1))
  fi
}

# One scenario's phases: a build, then a test that ended as STATUS after
# SECONDS.
scenario() {
  printf '{"scenario":"Mutant","summary":"%s","log_path":"log","diff_path":null,"phase_results":[
    {"phase":"Build","duration":30.0,"process_status":"Success","argv":["cargo"]},
    {"phase":"Test","duration":%s,"process_status":%s,"argv":["cargo"]}]}' "$1" "$2" "$3"
}

# outcomes NAME TIMEOUTS SCENARIO...: an outcomes.json at $tmp/NAME.
outcomes() {
  local name=$1 timeouts=$2
  shift 2
  local joined
  joined=$(
    IFS=,
    echo "$*"
  )
  printf '{"outcomes":[%s],"total_mutants":%d,"missed":0,"caught":0,"timeout":%d,"unviable":0,"success":0,"cargo_mutants_version":"25.0.0"}' \
    "$joined" "$#" "$timeouts" >"$tmp/$name.json"
  echo "$tmp/$name.json"
}

# Sizing: three times the suite, and never under a minute.
check 0 360 "three times a two-minute suite" -- size 120
check 0 60 "a suite of a few seconds still gets a minute" -- size 5
check 0 60 "three times a 15 s suite is under the floor, so the floor" -- size 15
check 0 75 "past the floor, three times the suite again" -- size 25
check 1 '::error::' "no measurement is not a reason to guess" -- size ''
check 1 '::error::' "a measurement that is not seconds" -- size 2m
check 1 '::error::' "a zero-second suite measured nothing" -- size 0
check 2 'usage' "no subcommand" --

# The margin: a caught mutant's test failed fast, a missed one's passed in
# about the suite's time, a hang ran to the timeout.
caught=$(scenario CaughtMutant 4.2 '{"Failure":101}')
missed=$(scenario MissedMutant 130.5 '"Success"')
slow=$(scenario MissedMutant 300.0 '"Success"')
hung=$(scenario Timeout 360.0 '"Timeout"')

fits=$(outcomes fits 1 "$caught" "$missed" "$hung")
check 0 '130.5s' "a missed mutant well inside the timeout" -- margin "$fits" 360

quicker=$(scenario MissedMutant 90.0 '"Success"')
two=$(outcomes two 0 "$quicker" "$missed")
check 0 '130.5s' "the longest of two passing runs is the one measured" -- margin "$two" 360
check 0 '1 mutant(s) timed out' "a hang is reported, and is not a passing run" -- margin "$fits" 360

drifted=$(outcomes drifted 0 "$caught" "$slow")
check 1 '::error::' "a passing run past 80% of the timeout" -- margin "$drifted" 360

caught_only=$(outcomes caught_only 0 "$caught")
check 0 'took 0s' "nothing passed, so nothing to measure against" -- margin "$caught_only" 360

empty=$(outcomes empty 0)
check 0 'took 0s' "a shard with no mutants" -- margin "$empty" 360

echo 'not json' >"$tmp/garbage.json"
check 1 '::error::' "something that is not outcomes" -- margin "$tmp/garbage.json" 360
check 1 '::error::' "no outcomes file" -- margin "$tmp/absent.json" 360
check 1 '::error::' "a timeout that is not seconds" -- margin "$fits" ''

if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed"
  exit 1
fi
echo "all cases pass"

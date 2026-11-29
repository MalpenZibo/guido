#!/usr/bin/env bash
# The mutation shards' test timeout, and the check that it still fits (#980).
#
# The shards skip cargo-mutants' unmutated baseline, because the `golden` job
# has already run the same tests on the same image. Skipping it is also what
# takes away cargo-mutants' own sizing: with a baseline it sets the timeout to
# five times the baseline's test run, but "the multiplier timeout options cannot
# be used when the baseline is skipped", so it has to be given one
# (https://github.com/sourcefrog/cargo-mutants/blob/main/book/src/timeouts.md).
#
# A fixed number ages as the suite grows. 120 s was ten times #277's slowest
# run, and by #977 a full run took longer than that. Every mutant no test caught
# in its first two minutes then read as TIMEOUT, so a caught mutant and a missed
# one looked the same. So the number is measured, not written down: `golden`
# times its run of the suite, and the shards are given a multiple of it.
#
#   mutants-timeout.sh size SECONDS
#       The timeout for a suite that took SECONDS to run once: three times it,
#       and never under a minute. Three, not cargo-mutants' five, because a
#       mutant that really hangs costs the whole timeout on a shard, and a
#       passing run on the same runner image does not come near three.
#
#   mutants-timeout.sh margin OUTCOMES_JSON TIMEOUT
#       Red when a test run that passed, which is a missed mutant's, took more
#       than 80% of TIMEOUT. A timeout sized from the suite should leave a
#       passing run far below it. One that comes close says the measurement and
#       the shards have drifted apart, before mutants start reading as timeouts
#       again rather than after.
#
#       Two things it cannot tell. A shard more than the whole timeout slower
#       than the measurement has no passing run left to look at, only
#       timeouts, and stays green: the count of timeouts is printed for that.
#       And one slow passing run may be the mutant itself, one that turns a
#       cache off for example, rather than the suite: its log says which.
set -euo pipefail

usage() {
  echo "::error::usage: $0 size SECONDS | margin OUTCOMES_JSON TIMEOUT" >&2
  exit 2
}

whole() {
  [[ "$1" =~ ^[0-9]+$ ]]
}

case "${1:-}" in
size)
  [ $# -eq 2 ] || usage
  if ! whole "$2" || [ "$2" -eq 0 ]; then
    # No measurement is not a reason to fall back to a guess: a guess is what
    # this script replaces.
    echo "::error::the golden job reported no test time to size the timeout from (got '$2')" >&2
    exit 1
  fi
  timeout=$(($2 * 3))
  [ "$timeout" -ge 60 ] || timeout=60
  echo "$timeout"
  ;;
margin)
  [ $# -eq 3 ] || usage
  outcomes=$2 timeout=$3
  whole "$timeout" && [ "$timeout" -gt 0 ] || {
    echo "::error::not a timeout in seconds: '$timeout'" >&2
    exit 1
  }
  [ -f "$outcomes" ] || {
    echo "::error::no $outcomes to read" >&2
    exit 1
  }
  if ! longest=$(jq -e '[.outcomes[].phase_results[]
      | select(.phase == "Test" and .process_status == "Success")
      | .duration] | max // 0' "$outcomes" 2>/dev/null); then
    echo "::error::$outcomes is not cargo-mutants' outcomes" >&2
    exit 1
  fi
  timeouts=$(jq '.timeout // 0' "$outcomes")
  echo "The longest test run that passed took ${longest}s, against a ${timeout}s timeout; ${timeouts} mutant(s) timed out."
  if jq -en --argjson longest "$longest" --argjson timeout "$timeout" \
    '$longest > $timeout * 0.8' >/dev/null; then
    echo "::error::a passing test run took ${longest}s, past 80% of the ${timeout}s timeout: the timeout no longer fits the suite, or that mutant slowed it down (see its log in mutants.out)"
    exit 1
  fi
  ;;
*)
  usage
  ;;
esac

#!/usr/bin/env bash
set -euo pipefail

case "${1:-}" in
  ffi)
    tests=(--test beta3_release_qa_e2e --test week59_values_e2e)
    export AVOCET_TEST_REQUIRE_CALLBACK=1 AVOCET_TEST_REQUIRE_PYTHON=1
    ;;
  gpu)
    tests=(--test fat_binary_e2e --test week66_tensor_e2e)
    ;;
  *)
    echo "usage: bash tools/run-platform-e2e.sh {ffi|gpu} [cargo test options]" >&2
    exit 2
    ;;
esac
suite=$1
shift

log=$(mktemp)
trap 'rm -f "$log"' EXIT
status=0
AVOCET_REQUIRE_E2E=1 cargo test --locked -p avocet-cli "${tests[@]}" "$@" -- --nocapture \
  2>&1 | tee "$log" || status=$?
skipped=$(awk '/AVOCET_E2E_SKIP: / { count++ } END { print count + 0 }' "$log")
summary="$suite E2E checks skipped or blocked by missing dependencies: $skipped"
echo "$summary"
if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
  echo "$summary" >> "$GITHUB_STEP_SUMMARY"
fi
if (( skipped > 0 )); then
  exit 1
fi
exit "$status"

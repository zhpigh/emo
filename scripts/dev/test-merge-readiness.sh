#!/usr/bin/env bash
# Hermetic: mock only read queries and a SHA-only GET; execute the actual jq
# filter on GitHub-shaped fixtures (no network or credentials).
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
helper="$root/scripts/dev/check-merge-readiness.sh"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export FIXTURE_DIR="$tmp" PATH="$tmp:$PATH"
export HEAD_SHA=1111111111111111111111111111111111111111 BASE_SHA=2222222222222222222222222222222222222222
cat >"$tmp/gh" <<'MOCK'
#!/usr/bin/env bash
set -eu
printf '.\n' >> "$FIXTURE_DIR/calls"
if [[ $# == 4 && $1 == api && $2 == "repos/{owner}/{repo}/compare/$BASE_SHA...$HEAD_SHA" && $3 == --jq && $4 == '.behind_by' ]]; then
  printf '%s\n' "${BEHIND:-0}"; exit 0
fi
if [[ $# == 12 && $1 == api && $2 == graphql && $3 == -F && $4 == 'owner={owner}' && $5 == -F && $6 == 'repo={repo}' && $7 == -F && $8 == pr=13 && $9 == -f && ${10} == 'query=query('* && ${10} != *mutation* && ${11} == --jq ]]; then
  case "${10}" in
    *'latestReviews(first:100)'*) jq -er "${12}" "$FIXTURE_DIR/snapshot" ;;
    *'headRefOid baseRef {target {oid}}'*) jq -er "${12}" "$FIXTURE_DIR/refs" ;;
    *) exit 90 ;;
  esac
  exit 0
fi
printf 'unexpected operation\n' >> "$FIXTURE_DIR/violation"; exit 90
MOCK
chmod +x "$tmp/gh"
gate='Completion gate and workspace build'
jq -n --arg h "$HEAD_SHA" --arg b "$BASE_SHA" --arg g "$gate" '
  def connection($nodes): {pageInfo:{hasNextPage:false},nodes:$nodes};
  {data:{repository:{pullRequest:{headRefOid:$h,state:"OPEN",isDraft:false,mergeable:"MERGEABLE",mergeStateStatus:"CLEAN",reviewDecision:"APPROVED",
    baseRef:{target:{oid:$b},branchProtectionRule:{requiredStatusCheckContexts:[$g]},rules:connection([])},
    latestReviews:connection([{state:"APPROVED",commit:{oid:$h}}]),reviewThreads:connection([]),
    statusCheckRollup:{commit:{oid:$h},contexts:connection([{name:$g,status:"COMPLETED",conclusion:"SUCCESS",isRequired:true,checkSuite:{app:{slug:"github-actions"}}}])}
  }}}}' >"$tmp/refs"
run() {
    local expected=$1 code=0; shift
    "$helper" "$@" >"$tmp/out" 2>"$tmp/err" || code=$?
    [[ $expected == "$code" && ! -f "$tmp/violation" ]] || { printf 'unexpected status %s (expected %s)\n' "$code" "$expected" >&2; exit 1; }
}
observe() {
    local expected=$1 change=$2 line=$3
    jq ".data.repository.pullRequest |= ($change)" "$tmp/refs" >"$tmp/snapshot"
    run "$expected" --pr 13
    grep -Fxq "$line" "$tmp/out"
}
run 0 --help
run 2
run 2 --pr $'1;\nUNTRUSTED_MARKER'
run 2 --UNTRUSTED_MARKER
! grep -q UNTRUSTED_MARKER "$tmp/out" "$tmp/err" || exit 1
[[ ! -e "$tmp/calls" ]]
observe 0 '.' 'required checks: PASS'
[[ $(wc -l < "$tmp/calls") -eq 3 ]]
grep -Fxq "PR head: $HEAD_SHA" "$tmp/out"
BEHIND=2 observe 1 '.' 'behind by: 2'
observe 1 '.mergeable="CONFLICTING"' 'mergeable: CONFLICTING (CLEAN)'
observe 1 '.state="CLOSED"' 'required checks: PASS'
observe 1 '.reviewThreads.nodes=[{isResolved:false}]' 'unresolved review threads: YES'
observe 2 '.reviewThreads.pageInfo.hasNextPage=true' 'unresolved review threads: UNKNOWN'
observe 1 '.latestReviews.nodes[0].commit.oid="old"' 'current-head approval: MISSING_OR_STALE'
observe 1 '.reviewDecision="CHANGES_REQUESTED"' 'current-head approval: MISSING_OR_STALE'
observe 1 '.baseRef.branchProtectionRule.requiredStatusCheckContexts += ["missing"]' 'required checks: NOT_PASSING'
observe 1 '.baseRef.branchProtectionRule=null' 'required checks: NOT_PASSING'
observe 0 '.baseRef.rules.nodes=[{type:"REQUIRED_STATUS_CHECKS",repositoryRuleset:{enforcement:"ACTIVE"},parameters:{requiredStatusChecks:[{context:.baseRef.branchProtectionRule.requiredStatusCheckContexts[0]}]}}] | .baseRef.branchProtectionRule=null' 'required checks: PASS'
for change in '.conclusion="FAILURE"' '.conclusion="SKIPPED"' '.conclusion="NEUTRAL"' '.isRequired=false' '.checkSuite.app.slug="other"' '.status="IN_PROGRESS"'; do
    observe 1 ".statusCheckRollup.contexts.nodes[0] |= ($change)" 'required checks: NOT_PASSING'
done
observe 2 '.statusCheckRollup.commit.oid="old"' 'required checks: UNKNOWN'
observe 2 '.statusCheckRollup.contexts.pageInfo.hasNextPage=true' 'required checks: UNKNOWN'
jq '.data.repository.pullRequest.headRefOid="3333333333333333333333333333333333333333"' "$tmp/refs" >"$tmp/snapshot"
run 2 13
[[ ! -s "$tmp/out" ]]
jq '.data.repository.pullRequest.mergeable="UNTRUSTED_MARKER"' "$tmp/refs" >"$tmp/snapshot"
run 2 13
! grep -q UNTRUSTED_MARKER "$tmp/out" "$tmp/err" || exit 1
ci="$root/.github/workflows/ci.yml"
grep -Fxq '  pull_request:' "$ci"
grep -A1 -Fx '  check:' "$ci" | grep -Fxq "    name: $gate"
printf 'merge readiness helper tests passed\n'

#!/usr/bin/env bash
# Observe a PR, never authorize or perform a merge. Only gh read requests.
set -eu
export LC_ALL=C GH_PROMPT_DISABLED=1 GH_PAGER=cat
usage() { printf '%s\n' 'Usage: check-merge-readiness.sh [--pr] <positive-pr-number>' 'Read-only GitHub snapshot; 0 = observed gates pass, 1 = blocked, 2 = unverifiable/usage.'; }
unknown() { printf '%s\n' 'Merge readiness unverifiable; retry with read access to the base repository.' >&2; exit 2; }
case "$#:${1:-}" in
    1:--help|1:-h) usage; exit 0 ;;
    2:--pr) shift ;;
    1:*) ;;
    *) usage >&2; exit 2 ;;
esac
[[ $1 =~ ^[1-9][0-9]{0,8}$ ]] || { usage >&2; exit 2; }
pr=$1
# Never print raw API/CLI diagnostics, ref names, review text, or context names.
# Compare immutable objects, not local tracking refs (which may be stale).
ref_query='query($owner:String!, $repo:String!, $pr:Int!) {
  repository(owner:$owner, name:$repo) {pullRequest(number:$pr) { headRefOid baseRef {target {oid}} }}
}'
query() { gh api graphql -F owner='{owner}' -F repo='{repo}' -F pr="$pr" -f query="$1" --jq "$2" 2>/dev/null; }
refs=$(query "$ref_query" '.data.repository.pullRequest | [.headRefOid,.baseRef.target.oid] | @tsv') || unknown
sha_re='^([0-9a-f]{40})[[:blank:]]([0-9a-f]{40})$'
[[ $refs =~ $sha_re ]] || unknown
head_sha=${BASH_REMATCH[1]} base_sha=${BASH_REMATCH[2]}
behind=$(gh api "repos/{owner}/{repo}/compare/$base_sha...$head_sha" --jq '.behind_by' 2>/dev/null) || unknown
[[ $behind =~ ^(0|[1-9][0-9]*)$ ]] || unknown

# Bound each connection; a partial result can never establish a passing gate.
# isRequired is GitHub's assessment for this PR, including app-bound rules.
snapshot_query='query($owner:String!, $repo:String!, $pr:Int!) {
  repository(owner:$owner, name:$repo) {pullRequest(number:$pr) {
    headRefOid state isDraft mergeable mergeStateStatus reviewDecision
    baseRef {target {oid}
      branchProtectionRule {requiredStatusCheckContexts}
      rules(first:100) {pageInfo {hasNextPage} nodes {type repositoryRuleset {enforcement}
        parameters {... on RequiredStatusChecksParameters {requiredStatusChecks {context}}}}}
    }
    statusCheckRollup {commit {oid} contexts(first:100) {pageInfo {hasNextPage} nodes {
      ... on CheckRun {name status conclusion isRequired(pullRequestNumber:$pr) checkSuite {app {slug}}}
      ... on StatusContext {context state isRequired(pullRequestNumber:$pr)}
    }}}
    latestReviews(first:100) {pageInfo {hasNextPage} nodes {state commit {oid}}}
    reviewThreads(first:100) {pageInfo {hasNextPage} nodes {isResolved}}
  }}
}'
# Run the fixed filter inside gh; only its closed vocabulary crosses into shell.
filter=$(<"${BASH_SOURCE[0]%/*}/merge-readiness.jq")
row=$(query "$snapshot_query" "$filter") || unknown
pattern='^([0-9a-f]{40}) ([0-9a-f]{40}) (OPEN|BLOCKED) (MERGEABLE|CONFLICTING|UNKNOWN) (CLEAN|BLOCKED|BEHIND|DIRTY|DRAFT|HAS_HOOKS|UNKNOWN|UNSTABLE) (PASS|NOT_PASSING|UNKNOWN) (YES|NO|UNKNOWN) (CURRENT|MISSING_OR_STALE|UNKNOWN)$'
[[ $row =~ $pattern ]] || unknown
[[ ${BASH_REMATCH[1]} == "$head_sha" && ${BASH_REMATCH[2]} == "$base_sha" ]] || unknown
open=${BASH_REMATCH[3]} mergeable=${BASH_REMATCH[4]} state=${BASH_REMATCH[5]}
checks=${BASH_REMATCH[6]} threads=${BASH_REMATCH[7]} approval=${BASH_REMATCH[8]}
printf 'PR head: %s\nbase SHA: %s\nbehind by: %s\nmergeable: %s (%s)\nrequired checks: %s\nunresolved review threads: %s\ncurrent-head approval: %s\n' \
    "$head_sha" "$base_sha" "$behind" "$mergeable" "$state" "$checks" "$threads" "$approval"
case "$checks $threads $approval $mergeable $state" in *UNKNOWN*) unknown ;; esac
[[ $open == OPEN && $behind == 0 && $mergeable == MERGEABLE && $state == CLEAN && $checks == PASS && $threads == NO && $approval == CURRENT ]] || exit 1
# This is a snapshot, not evidence of administrator enforcement or reviewer identity.

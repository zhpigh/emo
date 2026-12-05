#!/usr/bin/env bash
# Read-only GitHub and local Git metadata; report goes to stdout only.
set -euo pipefail

usage() {
    printf '%s\n' 'Usage: collect-dev-speed.sh OWNER/REPO FROM_UTC UNTIL_UTC [EVENTS.json]' \
        'Collect PRs merged in [FROM, UNTIL); use YYYY-MM-DDTHH:MM:SSZ.' \
        'Requires gh, git and jq 1.6+. Run from the repository root.' \
        'Optional events: explicitly linked metadata only; see docs/engineering/worker-spec-template.md.'
}

if [[ ${1:-} == --help ]]; then usage; exit 0; fi
if (( $# < 3 || $# > 4 )) || [[ ! $1 =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]]; then
    usage >&2
    exit 2
fi
repo=$1
if ! jq -en --arg from "$2" --arg until "$3" '
    def utc: test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
        and (. as $s | try ((fromdateiso8601 | todateiso8601) == $s) catch false);
    ($from | utc) and ($until | utc) and $from < $until
    and $until <= (now | todateiso8601)' >/dev/null; then
    printf '%s\n' 'Expected a nonempty UTC window ending no later than now.' >&2
    exit 2
fi
from=$2
until=$3
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
head=$(git rev-parse --verify HEAD)

# REST sends full objects to gh in memory; --jq emits only the fields below.
# No comments, diffs, logs, task specs, or review text are selected or saved.
export GH_DEBUG= GH_PROMPT_DISABLED=1
prs=$(gh api --method GET --paginate "repos/$repo/pulls?state=closed&per_page=100" \
    --jq '.[] | select(.merged_at != null) | {number, created_at, merged_at, head_sha: .head.sha, author_id: .user.id}' \
    | jq -sc --arg from "$from" --arg until "$until" \
        'map(select(.merged_at >= $from and .merged_at < $until)) | sort_by(.number)')

collect_records() {
    local pr number sha author commits reviews ci
    while IFS= read -r pr; do
        [[ -n $pr ]] || continue
        number=$(printf '%s\n' "$pr" | jq -er '.number | select(type == "number" and . > 0 and floor == .)') || return 1
        sha=$(printf '%s\n' "$pr" | jq -er '.head_sha | select(test("^[a-f0-9]{40}$"))') || return 1
        author=$(printf '%s\n' "$pr" | jq -ec '.author_id | select(type == "number" and . > 0 and floor == .)') || return 1
        commits=$(gh api --method GET --paginate "repos/$repo/pulls/$number/commits?per_page=100" \
            --jq '.[] | select((.parents | length) <= 1) | .commit.author.date' \
            | jq -Rsc 'split("\n") | map(select(length > 0))') || return 1
        # Compare numeric actor IDs transiently; never include them in the report.
        reviews=$(gh api --method GET --paginate "repos/$repo/pulls/$number/reviews?per_page=100" \
            --jq ".[] | select(.user.type == \"User\" and .user.id != $author and .submitted_at != null) | {at: .submitted_at, state}" \
            | jq -sc '.') || return 1
        ci=$(gh api --method GET --paginate "repos/$repo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$sha&per_page=100" \
            --jq '.workflow_runs[] | select(.status == "completed" and .run_attempt == 1) | {id, sha: .head_sha, created_at, updated_at}' \
            | jq -sc '.') || return 1
        printf '%s\n' "$pr" | jq -c --argjson commits "$commits" --argjson reviews "$reviews" --argjson ci "$ci" \
            'del(.author_id) + {commits: $commits, reviews: $reviews, ci: $ci}' || return 1
    done
}
records=$(printf '%s\n' "$prs" | jq -c '.[]' | collect_records)

# Check per-PR collection completeness before emitting any report.
if [[ $(jq -s length <<<"$records") != $(jq length <<<"$prs") ]]; then
    printf '%s\n' 'Incomplete PR metadata; no report produced.' >&2
    exit 1
fi
printf '%s\n' "$records" | jq -es --arg repository "$repo" --arg head "$head" \
    --arg from "$from" --arg until "$until" --slurpfile events "${4:-/dev/null}" \
    -f "$script_dir/dev-speed-metrics.jq"

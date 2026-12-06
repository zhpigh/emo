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
if (( $# < 3 || $# > 4 )) || [[ ! $1 =~ ^[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9_.-]+$ ]] || [[ ${1#*/} == . || ${1#*/} == .. ]]; then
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

# REST sends full objects to gh in memory; --jq emits only the fields below.
# No comments, diffs, logs, task specs, or review text are selected or saved.
export GH_DEBUG= GH_PROMPT_DISABLED=1
head=$(git rev-parse --verify HEAD)
if ! remote_head=$(gh api --method GET "repos/$repo/commits/$head" --jq '.sha'); then
    printf '%s\n' 'Could not verify local HEAD in the requested repository.' >&2
    exit 1
fi
if [[ $remote_head != "$head" ]]; then
    printf '%s\n' 'Local HEAD does not belong to the requested repository.' >&2
    exit 1
fi

# Search merged PRs server-side instead of paginating the changing closed-PR
# list. Search is eventually consistent, so validate each pass and require two
# consecutive complete sorted-ID passes to match (at most three passes). This
# fails closed on observed instability but is not a snapshot-consistency guarantee.
query=$(jq -nr --arg repo "$repo" --arg from "$from" --arg until "$until" \
    '"repo:\($repo) is:pr is:merged merged:\($from)..\($until)" | @uri')
collect_search_pass() {
    local search_pages
    search_pages=$(gh api --method GET --paginate "search/issues?q=$query&per_page=100" \
        --jq '{total_count, incomplete_results, items: [.items[] | {number}]}') || return 1
    printf '%s\n' "$search_pages" | jq -sc '
        def valid_number: type == "number" and . > 0 and floor == .;
        def valid_count: type == "number" and . >= 0 and floor == .;
        if (length == 0 or (all(.[];
            type == "object" and (.total_count | valid_count)
            and .incomplete_results == false
            and (.items | type == "array")
            and all(.items[]; type == "object" and (.number | valid_number))) | not))
        then error("Invalid merged-PR search response")
        else
            (map(.total_count) | unique) as $counts
            | (map(.items[])) as $items
            | if ($counts | length) != 1 then error("Inconsistent merged-PR search counts")
              elif ($items | length) != ($items | map(.number) | unique | length)
              then error("Duplicate merged-PR search results")
              elif ($items | length) != $counts[0]
              then error("Incomplete merged-PR search results")
              else $items | map(.number) | sort
              end
        end'
}
search_rows=
for attempt in 1 2 3; do
    candidate=$(collect_search_pass) || exit 1
    if [[ -z $search_rows ]]; then
        search_rows=$candidate
    elif [[ $candidate == "$search_rows" ]]; then
        break
    elif (( attempt == 3 )); then
        printf '%s\n' 'Merged-PR search did not stabilize after 3 passes; no report produced.' >&2
        exit 1
    else
        search_rows=$candidate
    fi
done

collect_prs() {
    local row number pr
    while IFS= read -r row; do
        [[ -n $row ]] || continue
        number=$(printf '%s\n' "$row" | jq -er 'select(type == "number" and . > 0 and floor == .)') || return 1
        pr=$(gh api --method GET "repos/$repo/pulls/$number" \
            --jq '{number, created_at, merged_at, head_sha: .head.sha, author_id: .user.id}') || return 1
        if ! printf '%s\n' "$pr" | jq -e --argjson number "$number" --arg from "$from" --arg until "$until" \
            '.number == $number and .merged_at != null and .merged_at >= $from and .merged_at < $until' >/dev/null; then
            printf 'Merged-PR search result %s changed during collection; no report produced.\n' "$number" >&2
            return 1
        fi
        printf '%s\n' "$pr"
    done
}
prs=$(printf '%s\n' "$search_rows" | jq -c '.[]' | collect_prs | jq -sc 'sort_by(.number)')

collect_records() {
    local pr number sha author commit_rows commits reviews pr_check_links pr_ci_run_ids ci
    while IFS= read -r pr; do
        [[ -n $pr ]] || continue
        number=$(printf '%s\n' "$pr" | jq -er '.number | select(type == "number" and . > 0 and floor == .)') || return 1
        sha=$(printf '%s\n' "$pr" | jq -er '.head_sha | select(test("^[a-f0-9]{40}$"))') || return 1
        author=$(printf '%s\n' "$pr" | jq -ec '.author_id | select(type == "number" and . > 0 and floor == .)') || return 1
        commit_rows=$(gh api --method GET --paginate "repos/$repo/pulls/$number/commits?per_page=100" \
            --jq '.[] | {parents: (.parents | length), at: .commit.author.date}' \
            | jq -sc '.') || return 1
        # GitHub exposes at most 250 PR commits. At the cap we cannot tell a
        # complete 250-commit PR from a truncated one, so fail closed.
        if [[ $(printf '%s\n' "$commit_rows" | jq 'length') -ge 250 ]]; then
            printf 'PR #%s reached GitHub 250-commit cap; no report produced.\n' "$number" >&2
            return 1
        fi
        commits=$(printf '%s\n' "$commit_rows" | jq -c 'map(select(.parents <= 1) | .at)') || return 1
        # The stable author ID stays in the local pipe, never in gh or jq argv.
        # Do not discard reviews with missing submitted_at: incomplete formal
        # review evidence must fail validation rather than look like no review.
        reviews=$(
            {
                printf '%s\n' "$author"
                gh api --method GET --paginate "repos/$repo/pulls/$number/reviews?per_page=100" \
                    --jq '.[] | {at: .submitted_at, state, user_id: .user.id, user_type: .user.type}'
            } | jq -sc '.[0] as $author | .[1:] | map(select(.user_type == "User" and .user_id != $author) | {at, state})'
        ) || return 1
        # GitHub can clear a workflow run's pull_requests list after merge. The
        # PR check rollup still links its check jobs to the intended PR, so use
        # those run IDs as the authoritative association instead of head SHA alone.
        pr_check_links=$(gh pr view "$number" --repo "$repo" --json statusCheckRollup \
            --jq '[.statusCheckRollup[]?.detailsUrl // empty]') || return 1
        pr_ci_run_ids=$(printf '%s\n' "$pr_check_links" \
            | jq -c '[.[] | select(type == "string") | capture("/actions/runs/(?<id>[0-9]+)").id | tonumber] | unique') || return 1
        ci=$(gh api --method GET --paginate "repos/$repo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$sha&per_page=100" \
            --jq '.workflow_runs[] | select(.status == "completed" and .run_attempt == 1) | {id, sha: .head_sha, created_at, updated_at, pr_numbers: [.pull_requests[]? | .number]}' \
            | jq -sc --arg sha "$sha" --argjson number "$number" --argjson run_ids "$pr_ci_run_ids" \
                'map(select(
                    .sha == $sha
                    and (
                        (((.pr_numbers // []) | index($number)) != null)
                        or (.id as $id | (($run_ids | index($id)) != null))
                    )
                ))') || return 1
        printf '%s\n' "$pr" | jq -c --argjson commits "$commits" --argjson reviews "$reviews" --argjson ci "$ci" \
            'del(.author_id) + {commits: $commits, reviews: $reviews, ci: $ci}' || return 1
    done
}
records=$(printf '%s\n' "$prs" | jq -c '.[]' | collect_records)

# Check per-PR collection completeness before emitting any report.
if [[ $(printf '%s\n' "$records" | jq -s length) != $(printf '%s\n' "$prs" | jq length) ]]; then
    printf '%s\n' 'Incomplete PR metadata; no report produced.' >&2
    exit 1
fi
printf '%s\n' "$records" | jq -es --arg repository "$repo" --arg head "$head" \
    --arg from "$from" --arg until "$until" --slurpfile events "${4:-/dev/null}" \
    -f "$script_dir/dev-speed-metrics.jq"

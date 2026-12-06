#!/usr/bin/env bash
# Read-only GitHub and local Git metadata; report goes to stdout only.
set -euo pipefail

usage() {
    printf '%s\n' 'Usage: collect-dev-speed.sh OWNER/REPO FROM_UTC UNTIL_UTC [EVENTS.json] [ROSTER.json] [OPEN_JSON]' \
        '       collect-dev-speed.sh --list-open-enrolled OWNER/REPO [ROSTER.json]' \
        'Collect PRs merged in [FROM, UNTIL); use YYYY-MM-DDTHH:MM:SSZ.' \
        'Requires gh, git and jq 1.6+. Run from the repository root.' \
        'Optional events: explicitly linked metadata only; see docs/engineering/worker-spec-template.md.' \
        'Roster defaults to docs/engineering/dev-speed-pilot.json; OPEN_JSON, when set, lists still-open enrolled PRs.'
}

valid_repo() {
    [[ $1 =~ ^[A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9_.-]+$ ]] \
        && [[ ${1#*/} != . && ${1#*/} != .. ]]
}

load_roster() {
    local path=$1
    if [[ ! -f $path ]]; then
        printf '%s\n' 'Pilot roster is missing; no report produced.' >&2
        return 1
    fi
    jq -e -f "$script_dir/validate-dev-speed-roster.jq" "$path"
}

if [[ ${1:-} == --help ]]; then
    usage
    exit 0
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
default_roster=$script_dir/../../docs/engineering/dev-speed-pilot.json

# This mode answers the pilot's still-open question directly. It emits only an
# array of enrolled PR numbers whose current GitHub state is open.
if [[ ${1:-} == --list-open-enrolled ]]; then
    if (( $# < 2 || $# > 3 )) || ! valid_repo "$2"; then
        usage >&2
        exit 2
    fi
    repo=$2
    roster_path=${3:-$default_roster}
    roster=$(load_roster "$roster_path") || exit 1
    open_rows=$(
        printf '%s\n' "$roster" | jq -c '.enrolled[].number' \
            | while IFS= read -r number; do
                [[ -n $number ]] || continue
                gh api --method GET "repos/$repo/pulls/$number" --jq '{number, state}' \
                    | jq -ce --argjson number "$number" \
                        'select(.number == $number and (.state == "open" or .state == "closed"))'
            done
    ) || exit 1
    printf '%s\n' "$open_rows" | jq -es 'map(select(.state == "open") | .number) | unique'
    exit 0
fi

if (( $# < 3 || $# > 6 )) || ! valid_repo "$1"; then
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
roster_path=${5:-$default_roster}
open_path=${6:-}
roster=$(load_roster "$roster_path") || exit 1

if [[ -n $open_path ]]; then
    if [[ ! -f $open_path ]]; then
        printf '%s\n' 'Open enrolled-PR input is missing; no report produced.' >&2
        exit 1
    fi
    open_prs=$(jq -e 'if type == "array" and all(.[];
        type == "number" and . > 0 and floor == .) and (. == (. | unique))
        then . else error("Invalid open enrolled-PR input") end' "$open_path") || exit 1
else
    open_prs=null
fi

enrolled_numbers=$(printf '%s\n' "$roster" | jq -c '[.enrolled[].number]')
if [[ $open_prs != null ]]; then
    if ! printf '%s\n' "$open_prs" | jq -e --argjson enrolled "$enrolled_numbers" \
        'all(.[]; . as $number | ($enrolled | index($number)) != null)' >/dev/null; then
        printf '%s\n' 'Open-PR input contains a PR absent from the enrollment roster.' >&2
        exit 1
    fi
fi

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
#
# GitHub's `merged:` range upper bound is inclusive, while the documented
# cohort window is half-open [FROM, UNTIL). A PR merged exactly at UNTIL is
# therefore returned by the search. Cohort membership is decided from the
# authoritative PR merge time when the PR record is collected, so a boundary
# result leaves the cohort instead of failing collection as a changed result.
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

# Keep GitHub search semantics stable and scope pilot collection locally. The
# metric layer repeats this roster filter, so a broader search response cannot
# add an unenrolled PR to pilot evaluation.
search_rows=$(printf '%s\n' "$search_rows" | jq -c --argjson enrolled "$enrolled_numbers" '
    if ($enrolled | length) == 0 then .
    else map(. as $number | select(($enrolled | index($number)) != null) | $number)
    end')

collect_prs() {
    local row number pr merged_at
    while IFS= read -r row; do
        [[ -n $row ]] || continue
        number=$(printf '%s\n' "$row" | jq -er 'select(type == "number" and . > 0 and floor == .)') || return 1
        pr=$(gh api --method GET "repos/$repo/pulls/$number" \
            --jq '{number, created_at, merged_at, head_sha: .head.sha, author_id: .user.id}') || return 1
        merged_at=$(printf '%s\n' "$pr" | jq -r '.merged_at // ""')
        if [[ -z $merged_at ]]; then
            printf 'Merged-PR search result %s is not merged; no report produced.\n' "$number" >&2
            return 1
        fi
        # Validate the returned record before any cohort decision. A result
        # that answers a different PR, or that carries a timestamp that is not
        # canonical UTC, is changed or malformed evidence: it fails closed
        # instead of quietly leaving the cohort and looking like a successful
        # but empty collection.
        if ! printf '%s\n' "$pr" | jq -e --argjson number "$number" '
            def utc: type == "string" and test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$")
                and (. as $s | try ((fromdateiso8601 | todateiso8601) == $s) catch false);
            .number == $number and (.merged_at | utc) and (.created_at | utc)
        ' >/dev/null; then
            printf 'Merged-PR search result %s changed during collection; no report produced.\n' "$number" >&2
            return 1
        fi
        # The documented cohort is [FROM, UNTIL), while GitHub's search upper
        # bound is inclusive. A valid PR merged exactly at UNTIL is a boundary
        # result: it leaves the cohort instead of failing collection as a
        # changed search result.
        if [[ $merged_at < $from || ! ( $merged_at < $until ) ]]; then
            continue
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
        # Validate every raw review row before excluding the author or bots so a
        # malformed independent CHANGES_REQUESTED row cannot disappear.
        # `commit_id` is preserved so a review can be bound to the exact PR head
        # it inspected, and the stable GitHub review `id` is preserved so each
        # change request stays individually traceable to its own handoff. A
        # pending review has no submitted timestamp; it is modelled explicitly
        # instead of aborting collection.
        reviews=$(
            {
                printf '%s\n' "$author"
                gh api --method GET --paginate "repos/$repo/pulls/$number/reviews?per_page=100" \
                    --jq '.[] | {at: .submitted_at, state, commit_id: .commit_id, id: .id, user: {id: .user.id, type: .user.type}}'
            } | jq -sc '
                def sha_or_null: . == null or (type == "string" and test("^[a-f0-9]{40}$"));
                .[0] as $author
                | if (.[1:] | all(type == "object"
                    and has("user") and (.user | type == "object")
                    and (.user.id | type == "number" and . > 0 and floor == .)
                    and (.user.type | IN("User", "Bot", "Organization", "EnterpriseUserAccount"))
                    and (.state | type == "string" and length > 0)
                    and has("at")
                    and (.id | type == "number" and . > 0 and floor == .)
                    and (.commit_id | sha_or_null)))
                  then [.[1:][] | select(.user.type == "User" and .user.id != $author) | {at, state, commit_id, id}]
                  else error("Malformed raw GitHub review metadata")
                  end'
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
            | jq -sc --arg sha "$sha" --argjson number "$number" --argjson run_ids "$pr_ci_run_ids" '
                map(select(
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
    --argjson roster "$roster" --argjson open_prs "$open_prs" \
    -f "$script_dir/dev-speed-metrics.jq"

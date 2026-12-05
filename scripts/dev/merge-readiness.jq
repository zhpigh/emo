# gh api --jq. Return enums, not untrusted names. Missing/truncated evidence
# cannot establish a pass. NEUTRAL/SKIPPED satisfy GitHub for ordinary required
# jobs but must never stand in for actually running our completion gate.
def complete: type == "object" and .pageInfo.hasNextPage == false and (.nodes | type == "array");
def name: .name // .context;
def passing: if has("conclusion") then .status == "COMPLETED" and
  (.conclusion == "SUCCESS" or .conclusion == "NEUTRAL" or .conclusion == "SKIPPED")
  else .state == "SUCCESS" end;
def checks:
  "Completion gate and workspace build" as $gate |
  .baseRef as $base | .statusCheckRollup as $rollup |
  if ($base.rules | complete | not) or ($rollup.contexts | complete | not) or
     $rollup.commit.oid != .headRefOid then "UNKNOWN"
  else
    # Include expected contexts even when no matching job has reported yet.
    ([ $base.branchProtectionRule.requiredStatusCheckContexts[]?,
       ($base.rules.nodes[] | select(.type == "REQUIRED_STATUS_CHECKS" and
         .repositoryRuleset.enforcement == "ACTIVE") | .parameters.requiredStatusChecks[].context)
     ] | unique) as $expected |
    ($rollup.contexts.nodes | map(select(.isRequired == true))) as $required |
    if ($expected | index($gate)) != null and
       all($expected[]; . as $ctx | any($required[]; name == $ctx)) and
       all($required[]; passing) and
       any($required[]; .name == $gate and .conclusion == "SUCCESS" and .checkSuite.app.slug == "github-actions") and
       all($required[] | select(name == $gate); .conclusion == "SUCCESS")
    then "PASS" else "NOT_PASSING" end
  end;
def threads:
  if any(.nodes[]?; .isResolved == false) then "YES"
  elif complete and all(.nodes[]; .isResolved == true) then "NO" else "UNKNOWN" end;
def approval:
  .headRefOid as $head |
  if (.latestReviews | complete | not) then "UNKNOWN"
  elif (.reviewDecision == null or .reviewDecision == "APPROVED") and
       any(.latestReviews.nodes[]; .state == "APPROVED" and .commit.oid == $head) and
       all(.latestReviews.nodes[]; .state != "CHANGES_REQUESTED") then "CURRENT"
  else "MISSING_OR_STALE" end;
.data.repository.pullRequest |
[.headRefOid, .baseRef.target.oid, (if .state == "OPEN" and .isDraft == false then "OPEN" else "BLOCKED" end),
 .mergeable, .mergeStateStatus, checks, (.reviewThreads | threads), approval] | join(" ")

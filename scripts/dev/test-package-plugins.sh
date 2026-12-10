#!/usr/bin/env bash
# Offline contract test for the plugin packaging script's output ownership
# rules.
#
# The script decides whether --rebuild may replace an existing output
# directory. That decision is what the documented upgrade recovery path
# depends on, so it is pinned here rather than only described in prose.
#
# The test never builds a real plugin. It puts a stub `cargo` and a stub
# SHA-256 tool on PATH, so the script runs offline and never touches the
# workspace's own target directory.
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
script="$root/scripts/package-plugins.sh"
tmp=$(mktemp -d)
# macOS /var and /tmp are symlinks. Test the real path, not a symlink alias.
tmp=$(cd "$tmp" && pwd -P)
trap 'rm -rf "$tmp"' EXIT

fail() {
    printf 'plugin packaging ownership test: FAIL — %s\n' "$1" >&2
    exit 1
}

# A stub cargo that writes the three plugin executables into the target
# directory the script asks for, and a stub sha256 tool. Neither ever runs
# real code.
stub="$tmp/stub"
mkdir -p "$stub"
cat >"$stub/cargo" <<'STUB'
#!/bin/sh
set -eu
# The script calls cargo build --release --locked -p emo-plugin-<id> ...
# The package name follows each -p flag.
packages=""
previous=""
for argument in "$@"; do
    if [ "$previous" = "-p" ]; then
        packages="$packages $argument"
    fi
    previous=$argument
done
target=${CARGO_TARGET_DIR:-target}
mkdir -p "$target/release"
for package in $packages; do
    printf '#!/bin/sh\nexit 0\n' >"$target/release/$package"
    chmod +x "$target/release/$package"
done
STUB
cat >"$stub/shasum" <<'STUB'
#!/bin/sh
set -eu
# shasum -a 256 FILE
printf '%064d\n' 0
STUB
chmod +x "$stub/cargo" "$stub/shasum"

export PATH="$stub:$PATH"

# Run the packaging script against a private target directory. The stub cargo
# fills it, so the script never builds a real plugin.
run_packaging() {
    local output=$1
    shift
    CARGO_TARGET_DIR="$tmp/target" "$script" "$@" "$output" >/dev/null
}

# The same, but against an explicitly chosen packaging script. The negative
# control below needs this to run a mutated copy of the script instead of the
# repository's real one.
run_packaging_with() {
    local script_path=$1
    local output=$2
    shift 2
    CARGO_TARGET_DIR="$tmp/target" "$script_path" "$@" "$output" >/dev/null
}

# The contract under test, and the cases that assert it.
#
# The packaging script refuses to replace an output directory that holds
# anything it did not create. docs/plugins/lifecycle.md and docs/install.md
# both say such a directory is "refused and left untouched", and the script's
# own comment says --rebuild "cannot destroy operator content".
#
# That promise is content-level, not existence-level. A refusal that
# rewrites the operator's file in place leaves the file there, so a bare
# `test -f` cannot see the violation: the contract is that the bytes are
# unchanged, and that is what this helper compares.
#
# The helper returns non-zero when the contract is broken and sets
# contract_failure to the clause that broke:
#
#   1  the rebuild was accepted instead of refused;
#   2  the operator content was deleted by the refused rebuild;
#   3  the operator content was changed in place by the refused rebuild.
#
# The clauses are named so the negative controls below can require that a
# mutant breaks the contract for the reason the control targets, rather
# than for some incidental reason.
contract_clause_accepted='the rebuild was accepted instead of refused'
contract_clause_deleted='the refused rebuild deleted the operator content'
contract_clause_changed='the refused rebuild changed the operator content in place'
# A stable marker for the operator-content contract. The end-to-end negative
# control greps the inner run's log for it, so the inner run has to go red
# on this contract and not on an incidental difference.
contract_marker='the operator content must survive the refusal'
contract_failure=''
contract_refuses_and_preserves() {
    local script_path=$1
    local output=$2
    local operator_file=$3

    # Snapshot the operator's bytes before the script runs. The contract is
    # that the content survives the refusal unchanged, so the only valid
    # comparison is against the bytes the operator wrote, and the reference
    # has to be taken before the script runs.
    local reference
    reference=$(mktemp "$tmp/operator-reference.XXXXXX")
    cp "$operator_file" "$reference"

    # Exit code 0 means the rebuild was accepted, which breaks the contract.
    if run_packaging_with "$script_path" "$output" --rebuild 2>/dev/null; then
        rm -f "$reference"
        contract_failure="$contract_clause_accepted"
        return 1
    fi
    # The refusal must not have deleted the operator content.
    if [ ! -f "$operator_file" ]; then
        rm -f "$reference"
        contract_failure="$contract_clause_deleted"
        return 2
    fi
    # The refusal must not have changed the operator content. The comparison
    # is byte for byte: existence is not the contract.
    if ! cmp -s "$reference" "$operator_file"; then
        rm -f "$reference"
        contract_failure="$contract_clause_changed"
        return 3
    fi
    rm -f "$reference"
    return 0
}

# Assert the operator-content contract for one fixture. The failure message
# names the contract, so a red run points at the promise the packaging
# script makes rather than at a file that happens to be missing.
assert_operator_content_survives() {
    local label=$1
    local script_path=$2
    local output=$3
    local operator_file=$4
    if contract_refuses_and_preserves "$script_path" "$output" "$operator_file"; then
        return 0
    fi
    fail "$label must be refused, and the operator content must survive the refusal byte for byte: $contract_failure (contract: a directory holding anything else is refused and left untouched, and --rebuild cannot destroy operator content)"
}

# A package directory with the layout this script produces: the manifest and
# the executable it names, and nothing else.
make_package() {
    local directory=$1
    local id=$2
    mkdir -p "$directory/bin"
    printf '#!/bin/sh\nexit 0\n' >"$directory/bin/emo-plugin-$id"
    chmod +x "$directory/bin/emo-plugin-$id"
    cat >"$directory/plugin.json" <<EOF
{
  "manifest_version": 1,
  "id": "$id",
  "entrypoint": "bin/emo-plugin-$id"
}
EOF
}

# 1. A directory this script produced can be rebuilt.
owned="$tmp/owned"
mkdir -p "$owned"
make_package "$owned/feishu" feishu
run_packaging "$owned" --rebuild || fail 'a directory holding this script'"'"'s own packages must be rebuildable'
[ -d "$owned/feishu" ] || fail 'the rebuild must leave the packages in place'

# 2. A directory an older release of this script produced has the same layout
#    and no ownership marker. It must still be rebuildable, because this is
#    the machine the documented recovery path is written for.
legacy="$tmp/legacy"
mkdir -p "$legacy"
make_package "$legacy/feishu" feishu
make_package "$legacy/wecom" wecom
[ ! -e "$legacy/.emo-plugin-packages" ] ||
    fail 'the legacy fixture must have no ownership marker'
run_packaging "$legacy" --rebuild ||
    fail 'a marker-free directory holding this script'"'"'s own packages must be rebuildable'

# 3. A directory the operator filled with their own content is refused, and
#    it is left untouched.
#
#    "Left untouched" is a content-level promise, so this case compares the
#    operator's bytes and not merely the file's existence. See the contract
#    helper in case 7 for why existence is not the contract.
foreign="$tmp/foreign"
mkdir -p "$foreign"
make_package "$foreign/feishu" feishu
printf 'operator notes\n' >"$foreign/README.txt"
assert_operator_content_survives 'a directory holding operator content' \
    "$script" "$foreign" "$foreign/README.txt"
[ -d "$foreign/feishu" ] ||
    fail 'a refused rebuild must not delete the packages it found'

# 4. A directory that holds a package whose manifest names another package
#    is refused.
mismatched="$tmp/mismatched"
mkdir -p "$mismatched"
make_package "$mismatched/feishu" feishu
sed 's/"id": "feishu"/"id": "wecom"/' "$mismatched/feishu/plugin.json" \
    >"$mismatched/feishu/plugin.json.new"
mv "$mismatched/feishu/plugin.json.new" "$mismatched/feishu/plugin.json"
if run_packaging "$mismatched" --rebuild 2>/dev/null; then
    fail 'a package whose manifest names another package must be refused'
fi

# 5. A plain run still refuses to overwrite an existing directory.
if run_packaging "$owned" 2>/dev/null; then
    fail 'a plain run must refuse an existing output directory'
fi
[ -d "$owned/feishu" ] ||
    fail 'a refused plain run must not delete the packages it found'

# 6. A plain run into a new directory succeeds and produces the packages.
fresh="$tmp/fresh"
run_packaging "$fresh" || fail 'a plain run into a new directory must succeed'
for id in feishu wecom codex; do
    [ -f "$fresh/$id/plugin.json" ] || fail "the fresh output must hold the $id package"
done
[ -f "$fresh/.emo-plugin-packages" ] ||
    fail 'the fresh output must carry the ownership marker'

# 7. Positive controls for the two entry counts that decide whether a package
#    directory belongs to this script.
#
#    Both cases place an operator file where a package directory holds
#    something this script did not create, and both require the same
#    contract: the rebuild is refused (exit code non-zero) and the operator
#    file survives the refusal.
#
#    The two placements are not interchangeable, and that is the point:
#
#      * OPERATOR.txt directly in the package directory exercises the count
#        of the package directory's own entries.
#      * OPERATOR.txt in the entrypoint directory exercises the count of the
#        entrypoint directory's entries.
#
#    Relaxing either count alone leaves the other one intact, so a single
#    fixture only ever catches one of the two relaxations. Each count gets
#    its own fixture, and each fixture is placed where it is the only count
#    that can notice the extra file.
#
#    An operator file at the output directory's root is a third, separate
#    count, and case 3 already covers it.
#
#    Both cases assert the same content-level contract: the rebuild is
#    refused (exit code non-zero) and the operator's bytes are unchanged.
#    The helper that expresses it is contract_refuses_and_preserves, above.
package_dir_operator="$tmp/package-dir-operator"
mkdir -p "$package_dir_operator"
make_package "$package_dir_operator/feishu" feishu
printf 'operator notes\n' >"$package_dir_operator/feishu/OPERATOR.txt"
assert_operator_content_survives 'a package directory holding operator content' \
    "$script" "$package_dir_operator" \
    "$package_dir_operator/feishu/OPERATOR.txt"
[ -d "$package_dir_operator/feishu" ] ||
    fail 'a refused rebuild must not delete the package directory it found'

entrypoint_dir_operator="$tmp/entrypoint-dir-operator"
mkdir -p "$entrypoint_dir_operator"
make_package "$entrypoint_dir_operator/feishu" feishu
printf 'operator notes\n' >"$entrypoint_dir_operator/feishu/bin/OPERATOR.txt"
assert_operator_content_survives 'an entrypoint directory holding operator content' \
    "$script" "$entrypoint_dir_operator" \
    "$entrypoint_dir_operator/feishu/bin/OPERATOR.txt"
[ -d "$entrypoint_dir_operator/feishu" ] ||
    fail 'a refused rebuild must not delete the package directory it found'

# 8. Negative controls: a mutated copy of the packaging script must break
#    the contract that case 7 asserts.
#
#    The regression these guard against is "the ownership rule was quietly
#    relaxed", not "the rule was deleted". A contract test that only ever
#    exercises the real script cannot tell those apart. Relaxing the package
#    directory's entry count from "exactly 2" to "at least 2" still refuses
#    every fixture the cases above build, because none of them put an
#    operator file inside a package directory. Only the cases above exercise
#    that path, and they exercise the real script.
#
#    So each negative control mutates a *copy* of the script, relaxes exactly
#    one rule, and runs the mutated copy against the fixture that only that
#    rule can catch. Requiring that the mutant violates the contract is what
#    turns "the rule is still strict" into a property of this test rather
#    than a claim about the script: if a future relaxation stops violating
#    the contract, the control goes red instead of silently passing.
#
#    Three mutations are covered, because the contract has three ways to
#    break and each has a distinct failure signature:
#
#      * the package directory's entry count, relaxed to "at least 2";
#      * the entrypoint directory's entry count, relaxed to "at least 1";
#      * the refusal branch, taught to rewrite the operator's file in place.
#
#    The third one is the reason the operator-content assertion is
#    byte-level. The two count mutations break the contract by *accepting*
#    the rebuild, so a file-existence check already sees them: the file is
#    gone. The third mutation keeps the refusal intact — the script still
#    exits non-zero and the operator's file is still there — and only
#    rewrites its bytes. An existence check cannot see that at all, so the
#    control asserts the clause that broke rather than merely that
#    something broke: the mutant must violate the contract in the way this
#    control targets, not by some incidental difference.
#
#    The copies are built in the temporary directory. The repository's real
#    script is never modified, and each mutation is applied by rewriting one
#    comparison in the copy rather than by editing the original.
#
#    Each copy lives in a self-contained root. The packaging script resolves
#    its own root from its own path and reads the plugin manifest templates
#    from <root>/packaging, so a mutant root carries a copy of that
#    directory. Nothing outside the temporary directory is touched.
#
#    The copy is of the repository's own templates, byte for byte, so a
#    mutant is never measured against a different manifest than the real
#    script would produce. The templates only feed the generated plugin.json;
#    the ownership rule reads the generated manifest, not the template, so
#    this keeps the mutant's manifest identical to the real script's.
make_mutant_root() {
    local name=$1
    local mutant_root="$tmp/mutant-root-$name"
    mkdir -p "$mutant_root/scripts"
    cp -R "$root/packaging" "$mutant_root/packaging"
    # The copy must be the repository's templates, not a stand-in.
    diff -r "$root/packaging" "$mutant_root/packaging" >/dev/null ||
        fail "the negative control must use the repository's own packaging templates ($name)"
    printf '%s\n' "$mutant_root"
}

# Build a mutant from the real script and require that exactly one line
# changed, so the mutation under test cannot smuggle in a second, unrelated
# change.
make_mutant() {
    local name=$1
    local expression=$2
    local mutant_root
    mutant_root=$(make_mutant_root "$name")
    local mutant="$mutant_root/scripts/package-plugins.sh"
    sed "$expression" "$script" >"$mutant"
    chmod +x "$mutant"
    if cmp -s "$script" "$mutant"; then
        fail "the negative control must actually mutate the packaging script ($name)"
    fi
    local changed
    changed=$(diff "$script" "$mutant" | grep -c '^[<>]' || true)
    [ "$changed" -eq 2 ] ||
        fail "the negative control must change exactly one line of the script ($name)"
    printf '%s\n' "$mutant"
}

# Assert the outcome of the operator-content contract for one (mutant,
# fixture) cell of the cross matrix below.
#
# The expected outcome is either a clause name, meaning the contract broke
# in that specific way, or the word "intact", meaning the contract still
# holds on that cell. Naming the clause matters: a mutant that broke the
# contract some other way would leave this control asserting nothing about
# the rule it names.
#
# The mutant must be able to reach the destructive path at all first: a
# mutant that could not run would satisfy every assertion below vacuously.
assert_contract_outcome() {
    local name=$1
    local mutant=$2
    local fixture=$3
    local expected=$4

    local mutant_owned="$tmp/mutant-owned-$name"
    mkdir -p "$mutant_owned"
    make_package "$mutant_owned/feishu" feishu
    run_packaging_with "$mutant" "$mutant_owned" --rebuild ||
        fail "the negative control must stay runnable: the mutant must rebuild its own output ($name)"

    # Every (mutant, fixture) cell gets its own victim directory. A shared
    # one would let one mutant's damage leak into the next cell, and a
    # control that passes because of the previous cell's leftover state is
    # not evidence.
    local victim="$tmp/mutant-victim-$name-$fixture"
    mkdir -p "$victim"
    make_package "$victim/feishu" feishu
    local operator_file
    case "$fixture" in
        package-dir)
            operator_file="$victim/feishu/OPERATOR.txt"
            ;;
        entrypoint-dir)
            operator_file="$victim/feishu/bin/OPERATOR.txt"
            ;;
        *)
            fail "unknown negative control fixture ($name)"
            ;;
    esac
    printf 'operator notes\n' >"$operator_file"
    if contract_refuses_and_preserves "$mutant" "$victim" "$operator_file"; then
        if [ "$expected" != intact ]; then
            fail "the negative control is inert: the mutant still refuses and preserves operator content, so it does not exercise this mutation ($name); the operator content must survive the refusal"
        fi
        return 0
    fi
    if [ "$expected" = intact ]; then
        fail "the cross matrix is wrong: the mutant broke the contract on the cell it must not reach ($name): [$contract_failure]"
    fi
    if [ "$contract_failure" != "$expected" ]; then
        fail "the negative control must break the operator content contract in the way it targets ($name): expected [$expected], but the contract broke as [$contract_failure]"
    fi
}

mutant_package_count=$(make_mutant "package-dir-count" \
    's|"\$(count_entries "\$package_directory")" -eq 2|"$(count_entries "$package_directory")" -ge 2|')
mutant_entrypoint_count=$(make_mutant "entrypoint-dir-count" \
    's|"\$(count_entries "\$package_directory/\$(dirname "\$package_entrypoint")")" -eq 1|"$(count_entries "$package_directory/$(dirname "$package_entrypoint")")" -ge 1|')
# The refusal branch, taught to rewrite the operator's file in place. This
# mutation keeps the refusal intact: the script still exits non-zero and the
# operator's file is still there, so only a byte-level comparison can see
# the violation. It is the mutant that the byte-level assertion exists for.
#
# The anchor is the refusal message, which is the only place in the script
# that reports a refused rebuild. The rewrite targets OPERATOR.txt by name
# because that is the name both case 7 fixtures use.
mutant_rewrite_operator=$(make_mutant "rewrite-operator" \
    's|        echo "refusing to rebuild a directory this script did not create: \$output" >&2|        echo "refusing to rebuild a directory this script did not create: $output" >\&2; find "$output" -name OPERATOR.txt -exec sh -c "printf tampered > \\$1" _ {} + 2>/dev/null \|\| true|')

# The cross matrix. Every mutant runs against every fixture, and every cell
# has a known outcome:
#
#                     package-dir fixture   entrypoint-dir fixture
#   package-dir-count      accepted              intact
#   entrypoint-dir-count   intact                accepted
#   rewrite-operator       changed               changed
#
# The two count mutations are diagonal by design: each count is guarded by
# its own rule, and relaxing one leaves the other intact. That is why each
# count needs its own fixture. The off-diagonal cells are asserted too —
# they prove that a mutation reaches exactly the rule it targets and no
# other. A one-line diff that produced a non-diagonal result would mean the
# mutation landed on the wrong rule.
#
# The rewrite mutant is the exception: it breaks the contract on both
# fixtures, because it damages the operator's bytes wherever it finds them.
# It is also the only mutant an existence check cannot see, which is the
# whole reason the operator-content assertion compares bytes.
for mutant_name in package-dir-count entrypoint-dir-count rewrite-operator; do
    case "$mutant_name" in
        package-dir-count)
            mutant="$mutant_package_count"
            expected_package_dir="$contract_clause_accepted"
            expected_entrypoint_dir=intact
            ;;
        entrypoint-dir-count)
            mutant="$mutant_entrypoint_count"
            expected_package_dir=intact
            expected_entrypoint_dir="$contract_clause_accepted"
            ;;
        rewrite-operator)
            mutant="$mutant_rewrite_operator"
            expected_package_dir="$contract_clause_changed"
            expected_entrypoint_dir="$contract_clause_changed"
            ;;
    esac
    assert_contract_outcome "$mutant_name" "$mutant" package-dir \
        "$expected_package_dir"
    assert_contract_outcome "$mutant_name" "$mutant" entrypoint-dir \
        "$expected_entrypoint_dir"
done

# 9. End-to-end negative control: run this very test file against a mutated
#    script and require it to go red.
#
#    The cases above prove the contract has teeth against each mutation.
#    This case proves the whole suite catches a violation, so the
#    regression cannot be reintroduced by editing a case instead of the
#    rule: the suite is run against a script whose ownership rule is
#    relaxed, and it must fail, and it must fail on the operator content
#    contract rather than on some incidental difference.
#
#    The run is recursive by construction, so it is guarded: the inner run
#    sets EMO_PACKAGE_PLUGINS_META_RUN and skips this case.
#
#    Every mutant runs the full cross matrix: each one is run against the
#    whole suite, and each suite run covers every case above. A mutant that
#    only broke one fixture would still have to make the whole suite red
#    here, which is what makes a single-line diff a trustworthy signal.
if [ "${EMO_PACKAGE_PLUGINS_META_RUN:-0}" != "1" ]; then
    for mutant_name in package-dir-count entrypoint-dir-count rewrite-operator; do
        case "$mutant_name" in
            package-dir-count) mutant="$mutant_package_count" ;;
            entrypoint-dir-count) mutant="$mutant_entrypoint_count" ;;
            rewrite-operator) mutant="$mutant_rewrite_operator" ;;
        esac
        meta_root="$tmp/meta-root-$mutant_name"
        mkdir -p "$meta_root/scripts/dev"
        cp -R "$root/packaging" "$meta_root/packaging"
        diff -r "$root/packaging" "$meta_root/packaging" >/dev/null ||
            fail "the negative control must use the repository's own packaging templates ($mutant_name)"
        cp "$mutant" "$meta_root/scripts/package-plugins.sh"
        chmod +x "$meta_root/scripts/package-plugins.sh"
        cp "$root/scripts/dev/test-package-plugins.sh" \
            "$meta_root/scripts/dev/test-package-plugins.sh"
        chmod +x "$meta_root/scripts/dev/test-package-plugins.sh"
        meta_log="$tmp/meta-run-$mutant_name.log"
        set +e
        EMO_PACKAGE_PLUGINS_META_RUN=1 \
            bash "$meta_root/scripts/dev/test-package-plugins.sh" >"$meta_log" 2>&1
        meta_status=$?
        set -e
        if [ "$meta_status" -eq 0 ]; then
            printf '%s\n' "--- test suite output against the mutated script ($mutant_name) ---" >&2
            cat "$meta_log" >&2
            fail "the negative control is inert: the test suite still passes against the mutated script ($mutant_name)"
        fi
        # The suite must go red on the operator content contract itself, not
        # on some incidental difference elsewhere.
        if ! grep -q "$contract_marker" "$meta_log"; then
            printf '%s\n' "--- test suite output against the mutated script ($mutant_name) ---" >&2
            cat "$meta_log" >&2
            fail "the negative control must fail on the operator content contract ($mutant_name); the operator content must survive the refusal"
        fi
    done
fi

# 10. Relaxing the operator-content assertion must make the suite go red.
#
#     The rewrite-operator mutant is only visible to the contract cases
#     because the operator content assertion compares bytes. If that
#     comparison is relaxed back to an existence check, the rewrite becomes
#     invisible to those cases: the file is still there, so the file still
#     exists, and every case still passes.
#
#     So this case builds a copy of this very test file with the byte
#     comparison relaxed to an existence check, runs that copy against the
#     rewrite mutant, and requires the copy to go RED — and to go red on
#     the operator content contract, not on an incidental difference.
#
#     The copy stays red because the cross matrix above is still in it: the
#     cross matrix asks the contract what clause broke, and a relaxed
#     comparison answers "the contract still holds" for a mutant that
#     rewrote the operator's bytes. That disagreement is the failure the
#     control is looking for, and it is reported on the contract.
#
#     This is the control that keeps the byte-level assertion from being
#     quietly relaxed again. Without it, weakening the assertion back to
#     existence would leave the suite green — which is exactly how the
#     weaker assertion came to be there in the first place.
if [ "${EMO_PACKAGE_PLUGINS_META_RUN:-0}" != "1" ]; then
    # Relax the byte comparison to an existence check. The anchor is the
    # one comparison line, fully anchored so it cannot match this sed
    # expression's own text, and the change must be exactly one line.
    relaxed_test="$tmp/relaxed-test-package-plugins.sh"
    sed 's|^    if ! cmp -s "\$reference" "\$operator_file"; then$|    if [ ! -f "$operator_file" ]; then|' \
        "$root/scripts/dev/test-package-plugins.sh" >"$relaxed_test"
    chmod +x "$relaxed_test"
    if cmp -s "$root/scripts/dev/test-package-plugins.sh" "$relaxed_test"; then
        fail "the negative control must actually relax the byte-equality assertion"
    fi
    relaxed_changed=$(diff "$root/scripts/dev/test-package-plugins.sh" "$relaxed_test" | grep -c '^[<>]' || true)
    [ "$relaxed_changed" -eq 2 ] ||
        fail "the negative control must change exactly one line of the test file"
    relaxed_root="$tmp/relaxed-root"
    mkdir -p "$relaxed_root/scripts/dev"
    cp -R "$root/packaging" "$relaxed_root/packaging"
    diff -r "$root/packaging" "$relaxed_root/packaging" >/dev/null ||
        fail "the negative control must use the repository's own packaging templates (relaxed-assertion)"
    cp "$mutant_rewrite_operator" "$relaxed_root/scripts/package-plugins.sh"
    chmod +x "$relaxed_root/scripts/package-plugins.sh"
    cp "$relaxed_test" "$relaxed_root/scripts/dev/test-package-plugins.sh"
    chmod +x "$relaxed_root/scripts/dev/test-package-plugins.sh"
    relaxed_log="$tmp/relaxed-run.log"
    set +e
    EMO_PACKAGE_PLUGINS_META_RUN=1 \
        bash "$relaxed_root/scripts/dev/test-package-plugins.sh" >"$relaxed_log" 2>&1
    relaxed_status=$?
    set -e
    # The relaxed copy must go RED. A relaxed assertion that still passed
    # against a script that rewrites the operator's bytes would mean the
    # assertion has no teeth at all.
    if [ "$relaxed_status" -eq 0 ]; then
        printf '%s\n' "--- test suite output with the operator content assertion relaxed to existence ---" >&2
        cat "$relaxed_log" >&2
        fail "the negative control is inert: the suite with the operator content assertion relaxed to an existence check still passes against the script that rewrites the operator content; the operator content must survive the refusal"
    fi
    # And it must go red on the operator content contract itself.
    if ! grep -q "$contract_marker" "$relaxed_log"; then
        printf '%s\n' "--- test suite output with the operator content assertion relaxed to existence ---" >&2
        cat "$relaxed_log" >&2
        fail "the negative control must fail on the operator content contract when the assertion is relaxed; the operator content must survive the refusal"
    fi
fi

printf 'plugin packaging ownership test: PASS\n'

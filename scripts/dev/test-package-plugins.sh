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

# The contract under test is expressed by contract_refuses_and_preserves
# below, next to the cases that assert it.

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
foreign="$tmp/foreign"
mkdir -p "$foreign"
make_package "$foreign/feishu" feishu
printf 'operator notes\n' >"$foreign/README.txt"
if run_packaging "$foreign" --rebuild 2>/dev/null; then
    fail 'a directory holding foreign content must be refused'
fi
[ -f "$foreign/README.txt" ] ||
    fail 'a refused rebuild must not delete operator content'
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
contract_refuses_and_preserves() {
    local script_path=$1
    local output=$2
    local operator_file=$3
    # Exit code 0 means the rebuild was accepted, which breaks the contract.
    if run_packaging_with "$script_path" "$output" --rebuild 2>/dev/null; then
        return 1
    fi
    # The refusal must not have deleted the operator content.
    [ -f "$operator_file" ] || return 2
    return 0
}

package_dir_operator="$tmp/package-dir-operator"
mkdir -p "$package_dir_operator"
make_package "$package_dir_operator/feishu" feishu
printf 'operator notes\n' >"$package_dir_operator/feishu/OPERATOR.txt"
contract_refuses_and_preserves "$script" "$package_dir_operator" \
    "$package_dir_operator/feishu/OPERATOR.txt" ||
    fail 'a package directory holding operator content must be refused, and the operator content must survive the refusal'
[ -d "$package_dir_operator/feishu" ] ||
    fail 'a refused rebuild must not delete the package directory it found'

entrypoint_dir_operator="$tmp/entrypoint-dir-operator"
mkdir -p "$entrypoint_dir_operator"
make_package "$entrypoint_dir_operator/feishu" feishu
printf 'operator notes\n' >"$entrypoint_dir_operator/feishu/bin/OPERATOR.txt"
contract_refuses_and_preserves "$script" "$entrypoint_dir_operator" \
    "$entrypoint_dir_operator/feishu/bin/OPERATOR.txt" ||
    fail 'an entrypoint directory holding operator content must be refused, and the operator content must survive the refusal'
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
#    one entry count, and runs the mutated copy against the fixture that
#    only that count can catch. The mutated copy accepts the rebuild and
#    deletes the operator file, so it violates the contract case 7 asserts.
#    Requiring that violation is what turns "the rule is still strict" into
#    a property of this test rather than a claim about the script: if a
#    future relaxation stops violating the contract, the control goes red
#    instead of silently passing.
#
#    Two mutations are covered, because the two counts are separate rules
#    with separate failure signatures:
#
#      * the package directory's entry count, relaxed to "at least 2";
#      * the entrypoint directory's entry count, relaxed to "at least 1".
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
        fail "the negative control must actually mutate the entry count check ($name)"
    fi
    local changed
    changed=$(diff "$script" "$mutant" | grep -c '^[<>]' || true)
    [ "$changed" -eq 2 ] ||
        fail "the negative control must change exactly one line of the script ($name)"
    printf '%s\n' "$mutant"
}

# Assert that a mutant breaks the contract for a given fixture. The mutant
# must be able to reach the destructive path at all first: a mutant that
# could not run would satisfy every assertion below vacuously.
assert_breaks_contract() {
    local name=$1
    local mutant=$2
    local fixture=$3

    local mutant_owned="$tmp/mutant-owned-$name"
    mkdir -p "$mutant_owned"
    make_package "$mutant_owned/feishu" feishu
    run_packaging_with "$mutant" "$mutant_owned" --rebuild ||
        fail "the negative control must stay runnable: the mutant must rebuild its own output ($name)"

    local victim="$tmp/mutant-victim-$name"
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
        fail "the negative control is inert: the relaxed script still refuses and preserves operator content, so it does not exercise this mutation ($name)"
    fi
}

mutant_package_count=$(make_mutant "package-dir-count" \
    's|"\$(count_entries "\$package_directory")" -eq 2|"$(count_entries "$package_directory")" -ge 2|')
assert_breaks_contract "package-dir-count" "$mutant_package_count" \
    "package-dir"

mutant_entrypoint_count=$(make_mutant "entrypoint-dir-count" \
    's|"\$(count_entries "\$package_directory/\$(dirname "\$package_entrypoint")")" -eq 1|"$(count_entries "$package_directory/$(dirname "$package_entrypoint")")" -ge 1|')
assert_breaks_contract "entrypoint-dir-count" "$mutant_entrypoint_count" \
    "entrypoint-dir"

# 9. End-to-end negative control: run this very test file against a relaxed
#    script and require it to go red.
#
#    The cases above prove the contract has teeth against each mutation.
#    This case proves the whole suite catches a relaxation, so the
#    regression cannot be reintroduced by editing a case instead of the
#    rule: the suite is run against a script whose ownership rule is
#    relaxed, and it must fail, and it must fail on the operator content
#    refusal rather than on some incidental difference.
#
#    The run is recursive by construction, so it is guarded: the inner run
#    sets EMO_PACKAGE_PLUGINS_META_RUN and skips this case.
if [ "${EMO_PACKAGE_PLUGINS_META_RUN:-0}" != "1" ]; then
    for mutant_name in package-dir-count entrypoint-dir-count; do
        case "$mutant_name" in
            package-dir-count) mutant="$mutant_package_count" ;;
            entrypoint-dir-count) mutant="$mutant_entrypoint_count" ;;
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
            printf '%s\n' "--- test suite output against the relaxed script ($mutant_name) ---" >&2
            cat "$meta_log" >&2
            fail "the negative control is inert: the test suite still passes against the relaxed script ($mutant_name)"
        fi
        if ! grep -q 'operator content must be refused' "$meta_log"; then
            printf '%s\n' "--- test suite output against the relaxed script ($mutant_name) ---" >&2
            cat "$meta_log" >&2
            fail "the negative control must fail on the operator content refusal ($mutant_name)"
        fi
    done
fi

printf 'plugin packaging ownership test: PASS\n'

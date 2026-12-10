#!/usr/bin/env python3
"""Generate the criterion's decision table as awk source.

The table is DERIVED from the measured matrix, so it cannot drift away
from what bash actually does. Regenerate it with:

    python3 scripts/dev/derive-guard-table.py scripts/dev/guard-matrix.tsv

The output is the body of op_masks() in scripts/dev/verify-channel.sh.

THE TABLE
---------
For each (prefix, operator, subscript kind) the table gives two masks:

    S  the states in which the SUBJECT itself aborts
    O  the states in which the OPERAND is evaluated

Both are bit masks over three states:

    unset   the variable does not exist
    empty   the variable exists and holds no elements
    full    the variable exists and holds at least one element

The array this guard protects is always assigned before it is expanded,
so it is never "unset": its mask only ever carries the "empty" and
"full" bits. Another variable can be unset, so its mask carries all
three.

The masks are the UNION over bash 3.2 and bash 5. The script runs under
bash 3.2 on the macOS CI lane and under bash 5 on the ubuntu lane, so a
form that aborts in either version must be reported.

HOW A CELL BECOMES A MASK
-------------------------
Each cell of the matrix is measured twice: once with a CONSTANT operand
(the "benign" variant) and once with an operand that holds an unset name
(the "unbound" variant).

    the benign variant aborts
        => the SUBJECT aborts in that state, so the state goes into S.

    the unbound variant aborts and the benign one does not
        => the abort came from the OPERAND, so the state goes into O.

A state in neither mask is a state in which the construct neither
aborts nor reaches its operand.

THE MEASURED VERDICT
--------------------
A matrix cell is 1 when the form ABORTED the script, judged by whether a
marker line placed after the form was reached. It is NOT judged by the
exit code: an arithmetic syntax error makes one command fail without
triggering errexit, so the exit code would say nothing about the abort
whenever the expansion happens to be the last command of the script.

See the header of scripts/dev/guard-matrix.tsv for the interpreters and
for the state space.
"""
import sys

# The states the matrix records, and the three the criterion uses.
MEASURED = ["unset", "empty", "oneword", "twowords", "onenumber"]
POPULATED = ["oneword", "twowords", "onenumber"]
# The mask is a STRING of state letters, because the awk on macOS is the
# BWK awk, which has no bitwise operators. "u" unset, "e" empty, "f" full.
LETTER = {"unset": "u", "empty": "e", "full": "f"}

# The empty prefix is written "none" in the matrix, so that every row
# splits into the same number of fields, and the "#" prefix is written
# "hash" so that no data row can be mistaken for a comment line.
PREFIXES = ["none", "!", "hash"]
OPS = ["plain", "plus", "cplus", "minus", "cminus", "equals", "cequals",
       "question", "cquestion", "bang", "hash", "hash2", "pct", "pct2",
       "slash", "slash2", "caret", "caret2", "comma", "comma2", "at",
       "tilde", "badcolon", "slice", "slicelen"]
KINDS = ["elem", "num", "name", "scalar"]


def load(path):
    cells = {}
    for lineno, line in enumerate(open(path), 1):
        if line.startswith("#") or not line.strip():
            continue
        fields = line.rstrip("\n").split("|")
        if len(fields) != 7:
            raise SystemExit(f"{path}:{lineno}: expected 7 fields, "
                             f"got {len(fields)}")
        prefix, op, kind, variant, state, c32, c52 = fields
        if prefix not in PREFIXES:
            raise SystemExit(f"{path}:{lineno}: unknown prefix {prefix!r}")
        if op not in OPS:
            raise SystemExit(f"{path}:{lineno}: unknown operator {op!r}")
        if kind not in KINDS:
            raise SystemExit(f"{path}:{lineno}: unknown kind {kind!r}")
        if variant not in ("benign", "unbound"):
            raise SystemExit(f"{path}:{lineno}: unknown variant {variant!r}")
        if state not in MEASURED:
            raise SystemExit(f"{path}:{lineno}: unknown state {state!r}")
        if c32 not in ("0", "1") or c52 not in ("0", "1"):
            raise SystemExit(f"{path}:{lineno}: verdict must be 0 or 1")
        cells.setdefault((prefix, op, kind, variant), {})[state] = (
            int(c32), int(c52))
    return cells


def collapse(states):
    out = set()
    for st in states:
        out.add("full" if st in POPULATED else st)
    return out


def mask(bits):
    return "".join(sorted(LETTER[b] for b in bits))


def main():
    cells = load(sys.argv[1])

    def aborted(prefix, op, kind, variant, state):
        """1 when the form aborted on EITHER interpreter."""
        row = cells.get((prefix, op, kind, variant), {})
        pair = row.get(state)
        if pair is None:
            # An operator that takes no operand has no operand to reach,
            # so the matrix records only the benign variant for it.
            return False
        return pair[0] != 0 or pair[1] != 0

    def masks(prefix, op, kind):
        subj, oper = set(), set()
        for st in MEASURED:
            benign = aborted(prefix, op, kind, "benign", st)
            unbound = aborted(prefix, op, kind, "unbound", st)
            if benign:
                subj.add(st)
            if unbound and not benign:
                oper.add(st)
        return mask(collapse(subj)), mask(collapse(oper))

    for prefix in PREFIXES:
        # The empty prefix is the "" that the criterion compares against.
        shown = {"none": "", "hash": "#"}.get(prefix, prefix)
        for op in OPS:
            print(f'            if (c_prefix == "{shown}" && c_op == "{op}") {{')
            for kind in KINDS:
                s, o = masks(prefix, op, kind)
                print(f'                if (c_sub_kind == "{kind}") '
                      f'{{ c_S = "{s}"; c_O = "{o}"; return }}')
            print("            }")


if __name__ == "__main__":
    main()

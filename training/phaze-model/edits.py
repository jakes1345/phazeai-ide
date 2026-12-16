"""Turn a before/after pair of a file into the `edit_file` calls that make it.

Each call replaces `old_text` with `new_text`, and `old_text` occurs exactly
once in the file at the moment the call runs, which is what Phaze's
`edit_file` needs (it refuses an ambiguous match unless given `context` or
`replace_all`). The calls run in order, so each one is planned on the text
the earlier ones left.

A change is grown by whole lines of context on both sides until its
`old_text` is unique and not blank. Nearby changes are merged into one call,
the way a person edits one region at a time.
"""

from __future__ import annotations

import difflib
from dataclasses import dataclass

# Changes separated by at most this many unchanged lines become one edit.
MERGE_GAP = 3
# The most context lines added on each side to make `old_text` unique.
MAX_CONTEXT = 8
# (lines before, lines after) to try: the fewest first, split as evenly as
# the file's edges allow.
CONTEXT_TRIES = sorted(
    ((before, after) for before in range(MAX_CONTEXT + 1) for after in range(MAX_CONTEXT + 1)),
    key=lambda t: (t[0] + t[1], abs(t[0] - t[1]), -t[1]),
)


@dataclass(frozen=True)
class Edit:
    old_text: str
    new_text: str


def occurrences(text: str, sub: str) -> int:
    """How many times `sub` occurs in `text`, overlapping ones included.

    Phaze's edit tool counts non-overlapping matches and replaces the first,
    so an `old_text` that also overlaps itself elsewhere ("x\nx\n" in
    "x\nx\nx\n") would pass its check and change the wrong place; such an
    anchor is never planned."""
    n, at = 0, text.find(sub)
    while at >= 0:
        n += 1
        at = text.find(sub, at + 1)
    return n


def _groups(a: list[str], b: list[str]) -> list[tuple[int, int, int, int]]:
    """Changed regions (i1, i2, j1, j2) of `a` -> `b`, nearby ones merged."""
    ops = [
        op
        for op in difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes()
        if op[0] != "equal"
    ]
    groups: list[list[int]] = []
    for _, i1, i2, j1, j2 in ops:
        if groups and i1 - groups[-1][1] <= MERGE_GAP:
            groups[-1][1] = i2
            groups[-1][3] = j2
        else:
            groups.append([i1, i2, j1, j2])
    return [tuple(g) for g in groups]


def plan_edits(old: str, new: str, max_edits: int = 6) -> list[Edit] | None:
    """The edits that turn `old` into `new`, or None when it can't be done
    in at most `max_edits` calls with unique anchors (then a whole-file
    `write_file` is the honest way to make the change)."""
    if old == new:
        return []
    a = old.splitlines(keepends=True)
    b = new.splitlines(keepends=True)
    groups = _groups(a, b)
    if not groups or len(groups) > max_edits:
        return None

    cur = list(a)
    shift = 0  # lines added minus lines removed by the edits so far
    edits: list[Edit] = []
    for i1, i2, j1, j2 in groups:
        s, e = i1 + shift, i2 + shift
        replacement = b[j1:j2]
        found = None
        for before, after in CONTEXT_TRIES:
            lo, hi = s - before, e + after
            if lo < 0 or hi > len(cur):
                continue
            old_text = "".join(cur[lo:hi])
            if not old_text.strip():
                continue
            if occurrences("".join(cur), old_text) != 1:
                continue
            new_text = "".join(cur[lo:s] + replacement + cur[e:hi])
            found = (lo, hi, old_text, new_text)
            break
        if found is None:
            return None
        lo, hi, old_text, new_text = found
        edits.append(Edit(old_text, new_text))
        cur = cur[:lo] + new_text.splitlines(keepends=True) + cur[hi:]
        shift += (j2 - j1) - (i2 - i1)

    if "".join(cur) != new:
        return None
    return edits


def apply_edits(text: str, edits: list[Edit]) -> str:
    """What Phaze's `edit_file` does with each edit, in order: it needs
    exactly one (non-overlapping) match and replaces it."""
    for edit in edits:
        if text.count(edit.old_text) != 1:
            raise ValueError(f"old_text occurs {text.count(edit.old_text)} times")
        text = text.replace(edit.old_text, edit.new_text, 1)
    return text

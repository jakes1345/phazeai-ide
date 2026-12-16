import random

import pytest

from edits import Edit, apply_edits, plan_edits


def check(old: str, new: str) -> list[Edit]:
    edits = plan_edits(old, new)
    assert edits is not None
    assert apply_edits(old, edits) == new
    for e in edits:
        assert e.old_text.strip()
    return edits


def test_single_line_change():
    old = "def add(a, b):\n    return a - b\n"
    edits = check(old, "def add(a, b):\n    return a + b\n")
    assert edits == [Edit("    return a - b\n", "    return a + b\n")]


def test_repeated_line_gets_context_until_unique():
    old = "a = 1\nx = 0\nb = 2\nx = 0\nc = 3\n"
    new = "a = 1\nx = 0\nb = 2\nx = 9\nc = 3\n"
    (edit,) = check(old, new)
    assert old.count(edit.old_text) == 1
    assert "x = 0" in edit.old_text and ("b = 2" in edit.old_text or "c = 3" in edit.old_text)


def test_insertion_and_deletion_at_both_ends():
    check("b\nc\n", "a\nb\nc\nd\n")
    check("a\nb\nc\nd\n", "b\nc\n")


def test_missing_trailing_newline():
    check("x = 1\ny = 2", "x = 1\ny = 3")
    check("x = 1\ny = 2\n", "x = 1\ny = 2")


def test_far_apart_changes_are_separate_edits_nearby_ones_merge():
    lines = [f"line {i}\n" for i in range(40)]
    old = "".join(lines)
    far = lines.copy()
    far[2], far[30] = "changed 2\n", "changed 30\n"
    assert len(check(old, "".join(far))) == 2
    near = lines.copy()
    near[10], near[12] = "changed 10\n", "changed 12\n"
    assert len(check(old, "".join(near))) == 1


def test_too_many_changes_means_rewrite():
    lines = [f"v{i}\n" for i in range(100)]
    new = [f"w{i}\n" if i % 10 == 0 else line for i, line in enumerate(lines)]
    assert plan_edits("".join(lines), "".join(new), max_edits=6) is None


def test_no_change():
    assert plan_edits("a\n", "a\n") == []


def test_only_blank_lines_cannot_anchor():
    # Every candidate old_text is blank or repeated: no safe edit exists.
    assert plan_edits("\n\n\n", "\n\nx\n\n") is None


@pytest.mark.parametrize("seed", range(40))
def test_random_changes_round_trip(seed):
    rng = random.Random(seed)
    words = ["foo", "bar", "baz", "x = 1", "return y", "}", "", "pass", "end"]
    old_lines = [rng.choice(words) + "\n" for _ in range(rng.randint(5, 40))]
    new_lines = list(old_lines)
    for _ in range(rng.randint(1, 4)):
        i = rng.randrange(len(new_lines) + 1)
        op = rng.choice(["ins", "del", "rep"])
        if op == "ins":
            new_lines.insert(i, f"new {rng.random():.6f}\n")
        elif new_lines and i < len(new_lines):
            if op == "del":
                del new_lines[i]
            else:
                new_lines[i] = f"rep {rng.random():.6f}\n"
    old, new = "".join(old_lines), "".join(new_lines)
    edits = plan_edits(old, new)
    if edits is not None:
        assert apply_edits(old, edits) == new


def test_anchor_that_overlaps_itself_is_never_used():
    # "x\nx\n" occurs once without overlaps in "x\nx\nx\n" but twice with
    # them; Phaze would replace the first and change the wrong lines.
    old, new = "x\nx\nx\n", "x\nx\ny\n"
    edits = check(old, new)
    from edits import occurrences

    text = old
    for e in edits:
        assert occurrences(text, e.old_text) == 1
        text = text.replace(e.old_text, e.new_text, 1)

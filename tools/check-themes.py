#!/usr/bin/env python3
"""
Check that themes.css and offline.html's inlined copy have not drifted.

offline.html has to inline the theme CSS (it is served when the server is
down), so it is a copy. This verifies the copy still matches the source and
that every theme is complete enough to render.

Exits non-zero on any problem, so it can be wired into a pre-commit hook or
CI:

    python3 tools/check-themes.py

What it checks
  1. offline.html's inlined themes match themes.css exactly.
  2. Every theme defines --theme-label and --theme-swatch (theme.js needs
     them to build the button).
  3. Every theme defines the same set of --color-* variables, so no theme
     renders with inherited defaults from another theme.
  4. No theme is defined twice.
"""

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
THEMES_CSS = os.path.join(ROOT, "public", "css", "themes.css")
OFFLINE = os.path.join(ROOT, "public", "offline.html")

# The variables every theme must set, so switching never leaves a stale value
# inherited from the previously active theme.
REQUIRED_COLORS = [
    "--color-bg",
    "--color-text-primary",
    "--color-text-secondary",
    "--color-accent",
    "--color-accent-bright",
    "--color-error",
    "--color-border",
    "--color-secondary-border",
    "--color-signature",
    "--color-bg-subtle-glow",
]

RULE_RE = re.compile(r'\[data-theme="([^"]+)"\]\s*\{(.*?)\n\}', re.S)


def parse_themes(text):
    """Return [(name, body)] for each [data-theme] block."""
    return [(m.group(1), m.group(2)) for m in RULE_RE.finditer(text)]


def main():
    problems = []

    src = open(THEMES_CSS, encoding="utf-8").read()
    themes = parse_themes(src)

    if not themes:
        print("FAIL: no themes found in themes.css")
        return 1

    # 4. duplicates
    names = [n for n, _ in themes]
    dupes = {n for n in names if names.count(n) > 1}
    if dupes:
        problems.append(f"duplicate theme definitions: {sorted(dupes)}")

    # 2 + 3. per-theme completeness
    for name, body in themes:
        if "--theme-label" not in body:
            problems.append(f"{name}: missing --theme-label (theme.js needs it for the button tooltip)")
        if "--theme-swatch" not in body:
            problems.append(f"{name}: missing --theme-swatch (theme.js needs it for the button colour)")
        # --theme-swatch-outline is optional; if present it must be a real
        # colour value, or the button would get an invalid border.
        mo = re.search(r"--theme-swatch-outline\s*:\s*([^;]+);", body)
        if mo and not re.match(r"^(#[0-9a-fA-F]{3,8}|rgb|hsl|var\()", mo.group(1).strip()):
            problems.append(f"{name}: --theme-swatch-outline is not a colour: {mo.group(1).strip()!r}")
        for var in REQUIRED_COLORS:
            if not re.search(re.escape(var) + r"\s*:", body):
                problems.append(f"{name}: missing {var}")

    # 1. offline.html copy matches
    off = open(OFFLINE, encoding="utf-8").read()
    off_themes = parse_themes(off)

    # offline.html also has scoped overrides like [data-theme="cyberdeck"] #foo,
    # which this regex won't match (it requires the rule to end at "}"), so
    # off_themes holds only the plain theme blocks.
    src_map = {n: b.strip() for n, b in themes}
    off_map = {n: b.strip() for n, b in off_themes}

    if set(src_map) != set(off_map):
        only_src = sorted(set(src_map) - set(off_map))
        only_off = sorted(set(off_map) - set(src_map))
        if only_src:
            problems.append(f"offline.html is missing themes: {only_src}")
        if only_off:
            problems.append(f"offline.html has themes not in themes.css: {only_off}")

    for name in sorted(set(src_map) & set(off_map)):
        if src_map[name] != off_map[name]:
            problems.append(
                f"offline.html copy of '{name}' differs from themes.css "
                f"-- run: python3 tools/sync-offline-themes.py"
            )

    # Report
    print(f"themes.css: {len(themes)} themes -> {', '.join(names)}")
    print(f"offline.html: {len(off_themes)} inlined")

    if problems:
        print()
        for p in problems:
            print(f"FAIL: {p}")
        return 1

    print("\nOK: themes are consistent")
    return 0


if __name__ == "__main__":
    sys.exit(main())

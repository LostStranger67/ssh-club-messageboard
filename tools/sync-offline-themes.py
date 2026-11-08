#!/usr/bin/env python3
"""
Regenerate the inlined theme CSS + switcher script inside public/offline.html.

offline.html is served when the origin server is down, so it cannot fetch
themes.css or theme.js -- everything it needs has to be inline. That makes it
a copy, and copies drift.

This script keeps it honest: it lifts the theme blocks out of themes.css and
the switcher out of theme.js, and splices both into offline.html between
marker comments. Run it after editing either file.

Usage:
    python3 tools/sync-offline-themes.py           # rewrite offline.html
    python3 tools/sync-offline-themes.py --check   # exit 1 if out of date
"""

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
THEMES_CSS = os.path.join(ROOT, "public", "css", "themes.css")
THEME_JS = os.path.join(ROOT, "public", "js", "theme.js")
OFFLINE = os.path.join(ROOT, "public", "offline.html")

CSS_BEGIN = "/* === BEGIN GENERATED THEMES (tools/sync-offline-themes.py) === */"
CSS_END = "/* === END GENERATED THEMES === */"
JS_BEGIN = "// === BEGIN GENERATED THEME SCRIPT (tools/sync-offline-themes.py) === "
JS_END = "// === END GENERATED THEME SCRIPT ==="


def build_css():
    """Theme blocks from themes.css, indented to sit inside offline.html's <style>."""
    src = open(THEMES_CSS, encoding="utf-8").read()

    # Drop the file's own header comment; offline.html has its own context.
    src = re.sub(r"^/\*.*?\*/\s*", "", src, count=1, flags=re.S)

    return f"{CSS_BEGIN}\n{src.strip()}\n{CSS_END}"


def build_js():
    """theme.js verbatim, so the offline switcher behaves identically."""
    src = open(THEME_JS, encoding="utf-8").read().strip()
    return f"{JS_BEGIN}\n{src}\n{JS_END}"


def splice(html, begin, end, payload, what):
    """Replace everything between `begin` and `end` (inclusive) with payload."""
    pattern = re.compile(re.escape(begin) + r".*?" + re.escape(end), re.S)
    if not pattern.search(html):
        raise SystemExit(
            f"markers for {what} not found in offline.html.\n"
            f"  expected: {begin!r} ... {end!r}"
        )
    return pattern.sub(lambda _: payload, html, count=1)


def main():
    check = "--check" in sys.argv

    html = open(OFFLINE, encoding="utf-8").read()
    new = splice(html, CSS_BEGIN, CSS_END, build_css(), "theme CSS")
    new = splice(new, JS_BEGIN, JS_END, build_js(), "theme script")

    if new == html:
        print("offline.html is up to date")
        return 0

    if check:
        print("offline.html is OUT OF DATE -- run: python3 tools/sync-offline-themes.py")
        return 1

    open(OFFLINE, "w", encoding="utf-8").write(new)
    print("offline.html: theme CSS and script regenerated")
    return 0


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""Regression tests for ci/jenkins/build-summary.py.

Runs the generator against a synthetic result.json and asserts:

  * build-description.txt is COMPACT PLAIN TEXT on SEPARATE LINES (no HTML, no
    <br>) — the shape that renders under Jenkins' default "Plain text" markup
    formatter instead of collapsing to one line;
  * build-summary.html contains a metric <table> and language bars, and
    HTML-ESCAPES dynamic language values (so a hostile name cannot inject markup
    into the badge panel).

Standard library only; no network, no pip.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(os.path.dirname(HERE), "build-summary.py")

PASSED = 0


def check(label: str, condition: bool) -> None:
    global PASSED
    if not condition:
        raise AssertionError(f"FAIL: {label}")
    PASSED += 1
    print(f"  ok: {label}")


def _sample_result() -> dict:
    # A language display name carrying HTML metacharacters proves escaping.
    return {
        "tool": {"version": "1.6.33"},
        "summary_totals": {
            "code_lines": 85000,
            "comment_lines": 12000,
            "blank_lines": 8997,
            "files_analyzed": 300,
        },
        "totals_by_language": [
            {"language": {"display_name": "Rust"}, "code_lines": 66000},
            {"language": {"display_name": "Shell"}, "code_lines": 6687},
            {"language": {"display_name": "C<&>Risky"}, "code_lines": 10},
        ],
    }


def _run(out_dir: str, src: str) -> None:
    subprocess.run(
        [sys.executable, SCRIPT, src, out_dir,
         "--scan-path", "whole repo",
         "--tests", "128/130",
         "--coverage", "82.4",
         "--style", "4-Space | 40% 80-col"],
        check=True,
        capture_output=True,
    )


def test_text_is_multiline_plaintext() -> None:
    print("build-description.txt is compact multiline plain text:")
    with tempfile.TemporaryDirectory() as out_dir:
        src = os.path.join(out_dir, "result.json")
        with open(src, "w", encoding="utf-8") as fh:
            json.dump(_sample_result(), fh)
        _run(out_dir, src)

        with open(os.path.join(out_dir, "build-description.txt"), encoding="utf-8") as fh:
            text = fh.read()
        lines = text.split("\n")
        check("contains separate lines (not one line)", len(lines) >= 4)
        check("no HTML <br> in the text description", "<br>" not in text)
        check("no &nbsp; HTML entity in the text description", "&nbsp;" not in text)
        check("title line present", lines[0] == "oxide-sloc · whole repo")
        check("Totals is its own line", any(ln.startswith("Totals:") for ln in lines))
        check("Totals uses | separators", any("|" in ln and ln.startswith("Totals:") for ln in lines))
        check("Version is its own line", any(ln.startswith("Version: oxide-sloc 1.6.33") for ln in lines))
        check("Languages folded onto one line", any(ln.startswith("Languages:") for ln in lines))


def test_html_has_table_and_escapes_values() -> None:
    print("build-summary.html has a metric table and escapes language values:")
    with tempfile.TemporaryDirectory() as out_dir:
        src = os.path.join(out_dir, "result.json")
        with open(src, "w", encoding="utf-8") as fh:
            json.dump(_sample_result(), fh)
        _run(out_dir, src)

        with open(os.path.join(out_dir, "build-summary.html"), encoding="utf-8") as fh:
            panel = fh.read()
        check("HTML panel contains a <table>", "<table" in panel)
        check("HTML panel renders language bars", "Language breakdown" in panel)
        check("hostile language name is HTML-escaped", "C&lt;&amp;&gt;Risky" in panel)
        check("raw unescaped metacharacters do NOT appear", "C<&>Risky" not in panel)


def main() -> int:
    test_text_is_multiline_plaintext()
    test_html_has_table_and_escapes_values()
    print(f"\nPASS - {PASSED} checks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

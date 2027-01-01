#!/usr/bin/env python3
"""Check check_lang_keys.py, which compares the nd- language keys with the code.

Each test builds a small repository in a temporary directory: a mod list,
en.rs, de.rs, template.rs and fr.rs (not complete yet), a settings page with
the run-time keys, a Dart screen and a Rust file. The clean tree passes;
each test plants one problem and looks for its line in the report.
"""

from __future__ import annotations

import contextlib
import io
import os
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import check_lang_keys as clk  # noqa: E402

HEAD = (
    "lazy_static::lazy_static! {\n"
    "pub static ref T: std::collections::HashMap<&'static str, &'static str> =\n"
    "    [\n"
)
FOOT = "    ].iter().cloned().collect();\n}\n"

EN = {
    "Status": "",
    "nd-home-title": "Your computers",
    "nd-home-count": "{} computers",
    "nd-tray-quit": "Quit",
    "nd-set-sound": "Play sounds",
    "nd-desc:nd-set-sound": "When someone connects.",
    "nd-desc:Use WebSocket": "Connect over port 443.",
    "nd-sec-general": "General",
    "nd-sec-general-lead": "How the app looks.",
}
DE = {
    "Status": "Status",
    "nd-home-title": "Deine Computer",
    "nd-home-count": "{} Computer",
    "nd-tray-quit": "Beenden",
    "nd-set-sound": "T\\u{f6}ne abspielen",
    "nd-desc:nd-set-sound": "Wenn sich jemand verbindet.",
    "nd-desc:Use WebSocket": "Verbinde \\\"über\\\" Port 443.",
    "nd-sec-general": "Allgemein",
    "nd-sec-general-lead": "Wie die App aussieht.",
}

SETTINGS = """\
Widget general(BuildContext context) {
  return _Card(title: 'nd-sec-general', children: [
    _OptionCheckBox(context, 'nd-set-sound', kOptionSound),
  ]);
}

Widget network(BuildContext context) {
  Widget switchRow(String label, String optionKey) => SettingsRow(
        label: translate(label),
        description: translateOrNull('nd-desc:$label'),
      );
  // switchRow('Commented out', kOption) is not a call.
  return Column(children: [switchRow('Use WebSocket', kOptionWebSocket)]);
}

Widget _Card({required String title, required List<Widget> children}) {
  return SettingsSection(
    title: translate(title),
    lead: translateOrNull('$title-lead'),
    children: children,
  );
}

Widget _OptionCheckBox(BuildContext context, String label, String key) {
  return SettingsRow(
    label: translate(label),
    description: translateOrNull('nd-desc:$label'),
  );
}
"""

HOME = """\
import 'nd_window.dart';

/* tr('nd-home-in-a-comment') */
Widget home(int n) => Column(children: [
      Text(tr('nd-home-title')),
      Text('${tr('nd-home-count', [n])}'),
      Container(key: const ValueKey('nd-home-list')),
      Text(bind.mainGetCommonSync(key: 'nd-update-check')),
    ]);
"""

TRAY = """\
pub fn quit_label() -> String {
    // translate("nd-tray-commented".to_owned())
    let _lifetime: &'static str = "x";
    let _c = '"';
    translate("nd-tray-quit".to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn quit() {
        assert_eq!(super::quit_label(), "Quit");
    }
}
"""


def lang_rs(entries: dict[str, str], extra: str = "") -> str:
    lines = [f'        ("{k}", "{v}"),\n' for k, v in entries.items()]
    return HEAD + "".join(lines) + extra + FOOT


class Tree:
    """A fake repository; files can be changed before running the check."""

    def __init__(self, root: Path):
        self.root = root
        self.write("src/lang.rs", "mod de;\nmod en;\nmod fr;\n\npub fn translate() {}\n")
        self.write("src/lang/en.rs", lang_rs(EN))
        self.write("src/lang/de.rs", lang_rs(DE))
        self.write("src/lang/template.rs", lang_rs({k: "" for k in EN}))
        self.write("src/lang/fr.rs", lang_rs({"nd-home-title": "Vos ordinateurs"}))
        self.write("flutter/lib/desktop/pages/desktop_setting_page.dart", SETTINGS)
        self.write("flutter/lib/home.dart", HOME)
        self.write("src/tray.rs", TRAY)
        (root / "libs").mkdir()

    def write(self, rel: str, text: str):
        p = self.root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text, encoding="utf-8")

    def read(self, rel: str) -> str:
        return (self.root / rel).read_text(encoding="utf-8")

    def replace(self, rel: str, old: str, new: str):
        text = self.read(rel)
        assert old in text, (rel, old)
        self.write(rel, text.replace(old, new, 1))

    def append_entry(self, lang: str, line: str):
        self.replace(f"src/lang/{lang}.rs", FOOT, line + "\n" + FOOT)

    def report(self, **kw) -> dict[str, list[str]]:
        return dict(clk.check(str(self.root), **kw).groups)


# The repository requires every language file to be complete. The test tree
# has a fr.rs with one nd- key, so the tests name the complete files.
SHIPPED_COMPLETE = clk.COMPLETE


class CheckTestCase(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.tree = Tree(Path(self._tmp.name))
        clk.COMPLETE = ("en", "de", "template")
        self.addCleanup(setattr, clk, "COMPLETE", SHIPPED_COMPLETE)

    def tearDown(self):
        self._tmp.cleanup()

    def group(self, report, title_start):
        found = [lines for title, lines in report.items() if title.startswith(title_start)]
        self.assertTrue(found, f"no group {title_start!r} in {report}")
        return found[0]

    def assertOnly(self, report, title_start, needle):
        """The report has exactly one problem, in the group, and it names needle."""
        self.assertEqual(sum(len(v) for v in report.values()), 1, report)
        lines = self.group(report, title_start)
        self.assertIn(needle, lines[0])


class CleanTree(CheckTestCase):
    def test_clean_tree_passes(self):
        self.assertEqual(self.tree.report(), {})
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = clk.main(["--root", str(self.tree.root)])
        self.assertEqual(code, 0, out.getvalue())

    def test_main_exits_1_and_prints_one_line_per_problem(self):
        self.tree.append_entry("en", '        ("nd-home-unused", "Unused"),')
        self.tree.append_entry("de", '        ("nd-home-unused", "Ungenutzt"),')
        self.tree.append_entry("template", '        ("nd-home-unused", ""),')
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = clk.main(["--root", str(self.tree.root)])
        self.assertEqual(code, 1)
        lines = out.getvalue().splitlines()
        self.assertEqual(lines[0], "4. en.rs has nd- keys the code doesn't use:")
        self.assertTrue(lines[1].startswith("  nd-home-unused  (en.rs:"), lines)
        self.assertEqual(lines[-1], "1 problem(s).")


class Rule1UsedButMissing(CheckTestCase):
    def test_literal_key_missing_in_en(self):
        self.tree.replace("flutter/lib/home.dart", "Text(tr('nd-home-title')),", "Text(tr('nd-home-title')), Text(tr('nd-home-new')),")
        self.assertOnly(self.tree.report(), "1. The code uses", "nd-home-new  (flutter/lib/home.dart:5)")

    def test_key_inside_an_interpolation_counts(self):
        self.tree.replace("flutter/lib/home.dart", "tr('nd-home-count', [n])", "tr('nd-home-counted', [n])")
        report = self.tree.report()
        self.assertIn("nd-home-counted  (flutter/lib/home.dart:6)", self.group(report, "1. The code uses"))
        self.assertIn("nd-home-count  (en.rs:", self.group(report, "4.")[0])

    def test_rust_key_missing_in_en(self):
        self.tree.replace("src/tray.rs", '"nd-tray-quit"', '"nd-tray-exit"')
        report = self.tree.report()
        self.assertEqual(self.group(report, "1. The code uses"), ["nd-tray-exit  (src/tray.rs:5)"])

    def test_rust_test_code_counts_for_missing(self):
        self.tree.replace("src/tray.rs", '"Quit");', '"Quit");\n        let _ = "nd-tray-only-in-test";')
        self.assertOnly(self.tree.report(), "1. The code uses", "nd-tray-only-in-test")

    def test_comments_widget_keys_and_not_text_keys_are_no_uses(self):
        # The clean tree has 'nd-home-in-a-comment', "nd-tray-commented",
        # ValueKey('nd-home-list') and 'nd-update-check' (NOT_TEXT); none is reported.
        scan = clk.scan_code(str(self.tree.root))
        self.assertNotIn("nd-home-in-a-comment", scan.uses)
        self.assertNotIn("nd-tray-commented", scan.uses)
        self.assertNotIn("nd-home-list", scan.uses)
        self.assertNotIn("nd-update-check", scan.uses)
        self.assertIn("nd-tray-quit", scan.uses)

    def test_unlisted_run_time_key(self):
        self.tree.replace("flutter/lib/home.dart", "Text(tr('nd-home-title')),", "Text(tr('nd-home-state-$state')),\n      Text(tr('nd-home-title')),")
        self.assertOnly(self.tree.report(), "1. The tables", "flutter/lib/home.dart:5: builds 'nd-home-state-$…'")

    def test_unlisted_rust_prefix(self):
        self.tree.replace("src/tray.rs", 'translate("nd-tray-quit".to_owned())', 'translate("nd-tray-quit".to_owned());\n    let _ = format!("nd-tray-{}", 1);\n    String::new()')
        self.assertOnly(self.tree.report(), "1. The tables", "src/tray.rs:6: builds 'nd-tray-{}'")

    def test_source_call_with_a_variable_fails(self):
        self.tree.replace("flutter/lib/desktop/pages/desktop_setting_page.dart", "_OptionCheckBox(context, 'nd-set-sound', kOptionSound)", "_OptionCheckBox(context, label, kOptionSound)")
        report = self.tree.report()
        self.assertIn(
            "setting descriptions: can't read the key from _OptionCheckBox() at flutter/lib/desktop/pages/desktop_setting_page.dart:3",
            self.group(report, "1. The tables"),
        )

    def test_construction_gone_fails(self):
        self.tree.replace("flutter/lib/desktop/pages/desktop_setting_page.dart", "lead: translateOrNull('$title-lead'),", "")
        report = self.tree.report()
        self.assertIn("section leads: flutter/lib/desktop/pages/desktop_setting_page.dart no longer builds {}-lead", self.group(report, "1. The tables"))

    def test_required_run_time_key_missing(self):
        table = [
            clk.RuntimeKey(
                name="states",
                file="flutter/lib/home.dart",
                site=r"nd-home-title",
                template="nd-home-state-{}",
                sources=[clk.Source("flutter/lib/home.dart", "stateRow", r"\s*" + clk._LIT)],
                required=True,
            )
        ]
        self.tree.replace("flutter/lib/home.dart", "Text(tr('nd-home-title')),", "Text(tr('nd-home-title')), stateRow('ready'),")
        with _patched(clk, "RUNTIME_KEYS", table):
            report = self.tree.report()
        self.assertIn("nd-home-state-ready  (built at flutter/lib/home.dart:5 via flutter/lib/home.dart:5)", self.group(report, "1. The code uses"))

    def test_prefix_entry_needs_one_key_and_marks_keys_used(self):
        table = [clk.RuntimeKey(name="tray states", file="src/tray.rs", site=r"nd-tray-quit", template="nd-tray-state-{}")]
        with _patched(clk, "RUNTIME_KEYS", table):
            report = self.tree.report()
            self.assertIn("nd-tray-state-*  (no key under the prefix of tray states)", self.group(report, "1. The code uses"))
            for lang in ("en", "de"):
                self.tree.append_entry(lang, '        ("nd-tray-state-on", "On"),')
            self.tree.append_entry("template", '        ("nd-tray-state-on", ""),')
            report = self.tree.report()
        # The prefix makes nd-tray-state-on used; the leads and descriptions
        # of the real table are gone, so those keys are unused now.
        self.assertNotIn("1. The code uses nd- keys that en.rs lacks:", report)
        unused = self.group(report, "4.")
        self.assertFalse(any("nd-tray-state-on" in l for l in unused), unused)
        self.assertTrue(any("nd-sec-general-lead" in l for l in unused), unused)

    def test_not_text_entry_that_is_a_text(self):
        self.tree.append_entry("en", '        ("nd-update-check", "Check"),')
        report = self.tree.report()
        self.assertIn("NOT_TEXT lists nd-update-check, but en.rs has it as a text", self.group(report, "1. The tables"))


class Rule2KeySets(CheckTestCase):
    def test_de_lacks_a_key(self):
        self.tree.replace("src/lang/de.rs", '        ("nd-tray-quit", "Beenden"),\n', "")
        self.assertOnly(self.tree.report(), "2. de.rs lacks", "nd-tray-quit")

    def test_template_lacks_a_key(self):
        self.tree.replace("src/lang/template.rs", '        ("nd-tray-quit", ""),\n', "")
        self.assertOnly(self.tree.report(), "2. template.rs lacks", "nd-tray-quit")

    def test_de_has_a_key_en_lacks(self):
        self.tree.append_entry("de", '        ("nd-home-old", "Alt"),')
        self.assertOnly(self.tree.report(), "2. de.rs has nd- keys that en.rs lacks", "nd-home-old  (de.rs:13)")

    def test_key_twice(self):
        self.tree.append_entry("de", '        ("nd-tray-quit", "Schließen"),')
        self.assertOnly(self.tree.report(), "2. de.rs has nd- keys twice", "nd-tray-quit (lines 7, 13)")

    def test_key_twice_in_en(self):
        self.tree.append_entry("en", '        ("nd-tray-quit", "Exit"),')
        self.assertOnly(self.tree.report(), "2. en.rs has nd- keys twice", "nd-tray-quit")

    def test_file_not_in_complete_may_lack_keys_but_not_add_any(self):
        # fr.rs has one nd- key of nine: allowed while fr is not in COMPLETE.
        self.assertEqual(self.tree.report(), {})
        self.tree.append_entry("fr", '        ("nd-home-old", "Vieux"),')
        self.assertOnly(self.tree.report(), "2. fr.rs has nd- keys that en.rs lacks", "nd-home-old")

    def test_all_requires_every_file(self):
        report = self.tree.report(all_complete=True)
        self.assertEqual(len(self.group(report, "2. fr.rs lacks")), len([k for k in EN if k.startswith("nd-")]) - 1)

    def test_complete_none_requires_every_file(self):
        with _patched(clk, "COMPLETE", None):
            report = self.tree.report()
        self.assertIn("nd-tray-quit", self.group(report, "2. fr.rs lacks"))

    def test_only_restricts_the_files(self):
        self.tree.replace("src/lang/de.rs", '        ("nd-tray-quit", "Beenden"),\n', "")
        self.assertEqual(self.tree.report(only=["en", "template"]), {})
        self.assertIn("2. de.rs lacks nd- keys that en.rs has:", self.tree.report(only=["de"]))

    def test_file_outside_the_mod_list_is_not_read(self):
        self.tree.write("src/lang/pt_PT.rs", "this is not a language file")
        self.assertEqual(self.tree.report(), {})


class Rule3Placeholders(CheckTestCase):
    def test_placeholder_dropped(self):
        self.tree.replace("src/lang/de.rs", '"{} Computer"', '"Computer"')
        self.assertOnly(self.tree.report(), "3.", "de.rs:6: nd-home-count has none, en.rs has 1x {}")

    def test_other_placeholder_style(self):
        self.tree.replace("src/lang/de.rs", '"{} Computer"', '"%s Computer"')
        self.assertOnly(self.tree.report(), "3.", "nd-home-count has 1x %s, en.rs has 1x {}")

    def test_pending_file_is_checked_too(self):
        self.tree.append_entry("fr", '        ("nd-home-count", "{} {} ordinateurs"),')
        self.assertOnly(self.tree.report(), "3.", "fr.rs:5: nd-home-count has 2x {}")


class Rule4Unused(CheckTestCase):
    def test_unused_key(self):
        for lang, text in (("en", "Old"), ("de", "Alt"), ("template", "")):
            self.tree.append_entry(lang, f'        ("nd-home-old", "{text}"),')
        self.assertOnly(self.tree.report(), "4.", "nd-home-old  (en.rs:13)")

    def test_key_only_a_rust_test_names_is_unused(self):
        self.tree.replace("src/tray.rs", 'translate("nd-tray-quit".to_owned())', "String::new()")
        self.tree.replace("src/tray.rs", '"Quit");', '"Quit");\n        let _ = "nd-tray-quit";')
        self.assertOnly(self.tree.report(), "4.", "nd-tray-quit")

    def test_run_time_keys_follow_the_code(self):
        # nd-sec-general-lead and nd-desc:nd-set-sound are only built at run
        # time; without the section and the switch they are unused.
        self.tree.replace("flutter/lib/desktop/pages/desktop_setting_page.dart", "_Card(title: 'nd-sec-general', children: [", "Column(children: [")
        self.tree.replace("flutter/lib/desktop/pages/desktop_setting_page.dart", "_OptionCheckBox(context, 'nd-set-sound', kOptionSound),", "")
        self.tree.replace("flutter/lib/home.dart", "Text(tr('nd-home-title')),", "Text(tr('nd-home-title')), _OptionCheckBox(context, 'nd-set-sound', k), Text(tr('nd-sec-general')),")
        report = self.tree.report()
        unused = self.group(report, "4.")
        self.assertEqual([l.split()[0] for l in unused], ["nd-desc:nd-set-sound", "nd-sec-general-lead"])

    def test_list_unused(self):
        for lang, text in (("en", "Old"), ("de", "Alt"), ("template", "")):
            self.tree.append_entry(lang, f'        ("nd-home-old", "{text}"),')
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = clk.main(["--root", str(self.tree.root), "--list-unused"])
        self.assertEqual((code, out.getvalue()), (0, "nd-home-old\n"))

    def test_list_missing(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = clk.main(["--root", str(self.tree.root), "--list-missing", "--only", "fr,de"])
        lines = out.getvalue().splitlines()
        self.assertEqual(code, 0)
        self.assertIn("fr.rs: nd-tray-quit", lines)
        self.assertNotIn("fr.rs: nd-home-title", lines)
        self.assertFalse(any(l.startswith("de.rs") for l in lines), lines)


class Rule5Parse(CheckTestCase):
    def test_bad_escape(self):
        self.tree.replace("src/lang/de.rs", '"Beenden"', '"Been\\qden"')
        report = self.tree.report()
        self.assertIn("de.rs:7: escape \\q is not allowed", self.group(report, "5. Language files that don't parse"))
        # The entry is lost, so de.rs lacks its key as well.
        self.assertIn("nd-tray-quit", self.group(report, "2. de.rs lacks"))

    def test_unclosed_string(self):
        self.tree.replace("src/lang/de.rs", '("nd-tray-quit", "Beenden"),', '("nd-tray-quit", "Beenden),')
        report = self.tree.report()
        self.assertIn("de.rs:7: string not closed", self.group(report, "5. Language files that don't parse"))

    def test_line_that_is_no_entry(self):
        self.tree.append_entry("de", '        "nd-home-loose",')
        report = self.tree.report()
        self.assertIn('de.rs:13: expected ("key", "value"),', self.group(report, "5. Language files that don't parse"))

    def test_missing_list(self):
        self.tree.write("src/lang/fr.rs", "pub fn nothing() {}\n")
        self.assertOnly(self.tree.report(), "5. Language files that don't parse", "fr.rs:1: no [ ... ].iter() list")

    def test_empty_text(self):
        self.tree.replace("src/lang/de.rs", '"Beenden"', '""')
        self.assertOnly(self.tree.report(), "5. Empty nd- texts", "de.rs:7: nd-tray-quit")

    def test_empty_texts_are_fine_in_template_and_outside_nd(self):
        # The clean tree has all of template.rs empty and "Status" empty in en.rs.
        self.assertEqual(self.tree.report(), {})

    def test_byte_order_mark(self):
        self.tree.write("src/lang/fr.rs", "﻿" + self.tree.read("src/lang/fr.rs"))
        self.assertEqual(self.tree.report(), {})


class Parser(unittest.TestCase):
    def test_escapes(self):
        key, value = clk.parse_entry(r'        ("k\"ey", "a \"b\" \\ \n \t \r \' \u{e9} \u{1F600}"),')
        self.assertEqual(key, 'k"ey')
        self.assertEqual(value, "a \"b\" \\ \n \t \r ' é \U0001F600")

    def test_quote_paren_comma_inside_the_value(self):
        key, value = clk.parse_entry(r'        ("nd-x", "say \"hi\"), then go"),')
        self.assertEqual((key, value), ("nd-x", 'say "hi"), then go'))
        key, value = clk.parse_entry(r'        ("nd-y", "ends with a backslash \\"),')
        self.assertEqual(value, "ends with a backslash \\")

    def test_trailing_comment(self):
        self.assertEqual(clk.parse_entry('    ("k", "v"), // note'), ("k", "v"))

    def test_rejected(self):
        bad = {
            r'    ("k", "\x41"),': "escape \\x",
            r'    ("k", "\u{D800}"),': "not a character",
            '    ("k", "' + "\\" + 'u00e9"),': "bad \\u escape",
            r'    ("k", "v")': "expected ),",
            r'    ("k", "v"), x': "unexpected text",
            r'    ("k" "v"),': "expected ,",
            r'    ("k", "v),': "string not closed",
        }
        for line, reason in bad.items():
            with self.assertRaises(ValueError, msg=line) as e:
                clk.parse_entry(line)
            self.assertIn(reason, str(e.exception), line)


class Scanner(unittest.TestCase):
    def test_dart(self):
        src = textwrap.dedent(
            """\
            // 'nd-comment'
            var a = 'nd-plain';
            var b = "${tr('nd-nested', ['${x}'])} and $y";
            var c = r'nd-raw-$x';
            var d = '''nd-triple''';
            /* /* nested */ 'nd-block' */
            var e = 'it\\'s nd-escaped';
            """
        )
        lits, _ = clk.scan_dart(src)
        whole = [l.value for l in lits if not l.interpolated]
        self.assertIn("nd-plain", whole)
        self.assertIn("nd-nested", whole)
        self.assertIn("nd-raw-$x", whole)
        self.assertIn("nd-triple", whole)
        self.assertIn("it's nd-escaped", whole)
        self.assertNotIn("nd-comment", whole)
        self.assertNotIn("nd-block", whole)
        self.assertIn("\x00 and \x00", [l.value for l in lits if l.interpolated])

    def test_rust(self):
        src = textwrap.dedent(
            """\
            fn f<'a>(x: &'a str) -> &'static str {
                let q = '"';
                let e = '\\'';
                /* "nd-comment" */
                let r = r#"nd-raw "quoted""#;
                let s = "nd-escaped \\"x\\"";
                let t = format!("nd-fmt-{}", x);
                "nd-plain"
            }
            """
        )
        lits, _ = clk.scan_rust(src)
        values = {l.value: l.interpolated for l in lits}
        self.assertEqual(values, {
            'nd-raw "quoted"': False,
            'nd-escaped "x"': False,
            "nd-fmt-{}": True,
            "nd-plain": False,
        })

    def test_rust_test_mods(self):
        src = 'fn a() { "x"; }\n#[cfg(test)]\nmod tests {\n    fn b() { "}"; }\n}\nfn c() {}\n'
        _, spans = clk.scan_rust(src)
        (start, end), = clk.rust_test_spans(src, spans)
        self.assertEqual(src[start:end], '#[cfg(test)]\nmod tests {\n    fn b() { "}"; }\n}')


@contextlib.contextmanager
def _patched(module, name, value):
    old = getattr(module, name)
    setattr(module, name, value)
    try:
        yield
    finally:
        setattr(module, name, old)


if __name__ == "__main__":
    unittest.main()

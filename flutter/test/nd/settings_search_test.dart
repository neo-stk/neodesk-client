// The settings search lists the settings of the Security page under the
// names and in the sections the page shows (L450). The page needs the client
// core to build, so this reads its code: the _Safety class in
// desktop_setting_page.dart. Keys are compared, so the texts agree in every
// language.

import 'dart:io';

import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/desktop/pages/settings/settings_index.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

String _securityPageCode() {
  final s = File('lib/desktop/pages/desktop_setting_page.dart')
      .readAsStringSync();
  return s.substring(
      s.indexOf('class _Safety extends'), s.indexOf('class _Network extends'));
}

/// The code of the Advanced page: the parts of _General it shows, the
/// session defaults (with rows from otherDefaultSettings),
/// printing, branding and the Wayland card.
String _advancedPageCode() {
  final s = File('lib/desktop/pages/desktop_setting_page.dart')
      .readAsStringSync();
  String part(String from, String to) =>
      s.substring(s.indexOf(from), s.indexOf(to));
  final w = File('lib/common/widgets/setting_widgets.dart').readAsStringSync();
  return [
    part('class _General extends', 'enum _AccessMode'),
    part('class _DisplayState extends', 'class _Account extends'),
    part('class _Printer extends', 'class _About extends'),
    part('class WaylandCard extends', 'class _CountDownButton extends'),
    w.substring(w.indexOf('otherDefaultSettings()'),
        w.indexOf('class TrackpadSpeedWidget')),
  ].join('\n');
}

/// The string literals of [code], comments left out.
Set<String> _literals(String code) {
  final out = <String>{};
  var i = 0;
  while (i < code.length) {
    if (code.startsWith('//', i)) {
      final end = code.indexOf('\n', i);
      if (end < 0) break;
      i = end;
      continue;
    }
    final c = code[i];
    if (c == "'" || c == '"') {
      final b = StringBuffer();
      var j = i + 1;
      while (j < code.length && code[j] != c) {
        if (code[j] == r'\') {
          b.write(code[j + 1]);
          j += 2;
          continue;
        }
        b.write(code[j]);
        j++;
      }
      out.add(b.toString());
      i = j + 1;
      continue;
    }
    i++;
  }
  return out;
}

void main() {
  privacyModeMethodTests();
  final code = _securityPageCode();
  final security = kSettingsIndex.where((e) => e.group == 'security').toList();

  test('search names only what the Security page shows', () {
    final names = _literals(code);
    final sections = RegExp(r'''_Card\(\s*title:\s*['"]([^'"]+)['"]''')
        .allMatches(code)
        .map((m) => m[1]!)
        .toSet();
    expect([
      for (final e in security)
        if (!names.contains(e.label)) e.label,
    ], isEmpty, reason: 'names the page does not have');
    expect([
      for (final e in security)
        if (!sections.contains(e.section)) '${e.label} in ${e.section}',
    ], isEmpty, reason: 'sections the page does not have');
  });

  // The General page calls the theme row Appearance; the search knew it as
  // Theme ("Farbgebung" in German), so searching for the name the page
  // shows found nothing. Texts are compared here: the recordings folder has
  // a key of its own in the index with the page's text.
  test('search names the General page settings as the page does', () {
    final s = File('lib/desktop/pages/desktop_setting_page.dart')
        .readAsStringSync();
    final names = _literals(s.substring(
        s.indexOf('class _General extends'), s.indexOf('enum _AccessMode')));
    // Account is a sign-in button with no name of its own on the page.
    final general = kSettingsIndex
        .where((e) => e.group == 'general' && e.section != 'nd-sec-account');
    for (final lang in ['en', 'de']) {
      useLanguage(lang);
      final texts = {for (final n in names) translate(n)};
      expect([
        for (final e in general)
          if (!texts.contains(translate(e.label))) translate(e.label),
      ], isEmpty, reason: 'names the General page does not show in $lang');
    }
  });

  test('search finds every switch of the Security page there', () {
    final switches = RegExp(r'''_OptionCheckBox\(\s*context,\s*['"]([^'"]+)['"]''')
        .allMatches(code)
        .map((m) => m[1]!);
    final indexed = {for (final e in security) e.label};
    expect([
      for (final s in switches)
        if (!indexed.contains(s)) s,
    ], isEmpty);
  });

  // The Advanced entries used the design's names for the privacy mode
  // method, the Wayland rows and printing, which the page never shows, and
  // one entry was for a Wayland button the page hides.
  test('search names the Advanced settings as the page does', () {
    final code = _advancedPageCode();
    final names = _literals(code);
    final advanced = kSettingsIndex.where((e) => e.group == 'advanced');
    expect([
      for (final e in advanced)
        if (!names.contains(e.label)) e.label,
    ], isEmpty, reason: 'names the Advanced page does not have');
    expect([
      for (final e in advanced)
        if (!names.contains(e.section)) '${e.label} in ${e.section}',
    ], isEmpty, reason: 'sections the Advanced page does not have');
  });
}

// neodeskapp/neodesk#434: Privacy mode method sat on Advanced under "New
// sessions you start", as if it set how the other computer blacks out. It
// is this computer's own setting and sits under "Black out your screen".
void privacyModeMethodTests() {
  const method = 'nd-set-row-privacy-mode-method';

  test('Privacy mode method follows Black out your screen on Security', () {
    final code = _securityPageCode();
    final perms = code.substring(code.indexOf("'Enable privacy mode'"),
        code.indexOf("'Enable remote configuration modification'"));
    expect(perms, contains('privacyModeMethod('));
    expect(code, contains("'$method'"));
    expect(_literals(_advancedPageCode()), isNot(contains(method)));
  });

  test('search lists Privacy mode method under Permissions', () {
    final i = kSettingsIndex.indexWhere((e) => e.label == method);
    final e = kSettingsIndex[i];
    expect('${e.group} ${e.section}', 'security Permissions');
    expect(kSettingsIndex[i - 1].label, 'Enable privacy mode');
  });
}

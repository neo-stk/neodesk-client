// The settings search described Clear branding as "Set by Fernhill IT.
// Without a server you can set name, logo, contact and color here." in
// every language: Fernhill IT is the sample company of the design and the
// docs, not the company that set anybody's branding.

import 'package:flutter_hbb/desktop/pages/settings/settings_index.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  test("no search description names the design's sample company", () {
    final languages = langCodes();
    expect(languages, contains('de'));
    final named = <String>[];
    for (final lang in languages) {
      final table = langTable(lang);
      for (final e in kSettingsIndex) {
        final text = table[e.desc] ?? '';
        if (text.contains('Fernhill')) named.add('$lang ${e.desc}: $text');
      }
    }
    expect(named, isEmpty);
  });
}

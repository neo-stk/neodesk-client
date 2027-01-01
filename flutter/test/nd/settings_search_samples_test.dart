// The settings search showed the design's examples as descriptions: Change
// ID came with the ID 418 205 739, whatever this computer's ID is, and the
// recordings folder with C:\Users\Tom\Videos\NeoDesk. Change ID says only
// when to change it now, in every language, and the recordings folder shows
// the folder this computer saves to.

import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/desktop/pages/settings/settings_index.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

SettingsIndexEntry _entry(String label) =>
    kSettingsIndex.firstWhere((e) => e.label == label);

void main() {
  test('Change ID names no example ID in any language', () {
    final e = _entry('Change ID');
    for (final lang in langCodes()) {
      useLanguage(lang);
      final text = settingsEntryText(e,
          permanentPasswordSet: false, translate: translate);
      expect(text, isNot(contains('418')), reason: lang);
    }
    useLanguage('en');
    expect(
        settingsEntryText(e, permanentPasswordSet: false, translate: translate),
        'Change it only if your admin asks you to.');
  });

  test('the recordings folder is the one this computer saves to', () {
    useLanguage('en');
    final e = _entry('nd-set-row-recordings-folder');
    expect(
        settingsEntryText(e,
            permanentPasswordSet: false,
            translate: translate,
            recordingsFolder: '/home/anna/Videos/NeoDesk'),
        '/home/anna/Videos/NeoDesk');
    expect(
        settingsEntryText(e, permanentPasswordSet: false, translate: translate),
        isNot(contains('Tom')));
  });

  test('other entries keep their description', () {
    useLanguage('en');
    expect(
        settingsEntryText(_entry('Set permanent password'),
            permanentPasswordSet: true, translate: translate),
        'Permanent password is set (hidden).');
    expect(
        settingsEntryText(_entry('Enable clipboard'),
            permanentPasswordSet: false, translate: translate),
        translate('nd-desc:Enable clipboard'));
  });
}

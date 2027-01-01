// The Language select's first entry names the language the app speaks for
// the system, "System (English)" as the design has it, instead of
// "Default" (neodeskapp/neodesk#421).

import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart'
    show systemLanguageCode, systemLanguageLabel;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

/// The codes and names as main_get_langs gives them: "Deutsch (de)".
Map<String, String> _clientLangs({bool hideCjk = false}) => {
      for (final MapEntry(key: code, value: name) in clientLangs().entries)
        if (!hideCjk || !RegExp(r'^(zh|ja|ko)').hasMatch(code))
          code: '$name ($code)',
    };

void main() {
  test('the system locale gives the code src/lang.rs resolves it to', () {
    expect(systemLanguageCode('de_DE'), 'de');
    expect(systemLanguageCode('de-AT'), 'de');
    expect(systemLanguageCode('en_US.UTF-8'), 'en');
    expect(systemLanguageCode('fr'), 'fr');
    expect(systemLanguageCode('zh_CN'), 'zh-cn');
    expect(systemLanguageCode('zh-Hans-CN'), 'zh-cn');
    expect(systemLanguageCode('zh_TW'), 'zh-tw');
  });

  test('the first entry names the system language', () {
    final langs = _clientLangs();
    expect(langs['de'], 'Deutsch (de)');
    useLanguage('en');
    expect(systemLanguageLabel('en_US', langs), 'System (English)');
    expect(systemLanguageLabel('de_DE', langs), 'System (Deutsch)');
    expect(systemLanguageLabel('zh-Hant-TW', langs), 'System (繁體中文)');
    useLanguage('de');
    expect(systemLanguageLabel('de-DE', langs), 'System (Deutsch)');
  });

  test('a system language the app has no texts for is English', () {
    useLanguage('en');
    expect(systemLanguageLabel('gd_GB', _clientLangs()), 'System (English)');
    expect(systemLanguageLabel('C', _clientLangs()), 'System (English)');
    // Linux on ARM hides Chinese, Japanese and Korean and speaks English.
    expect(systemLanguageLabel('ja_JP', _clientLangs(hideCjk: true)),
        'System (English)');
  });
}

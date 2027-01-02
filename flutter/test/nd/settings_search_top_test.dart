// A search with few results drew them in the middle of the settings page:
// the results shrank to their height and the page's Row centred them
// (neo-stk/neodesk#462). They start at the top now, as a page does.

import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  for (final b in Brightness.values) {
    testWidgets('one search result starts at the top of the page ($b)',
        (tester) async {
      await pumpScreen(
        tester,
        // As desktop_setting_page.dart lays it out: the navigation, then the
        // content in an Expanded of a Row.
        Builder(
          builder: (context) => Container(
            color: context.nd.bg,
            child: Row(children: [
              const SizedBox(width: 200),
              Expanded(
                child: SettingsContent(
                  searching: true,
                  pages: PageView(children: [Container()]),
                  results:
                      const SettingsSearchResults(query: 'recordings', hits: [
                    SettingsSearchHit(label: 'Recordings', path: 'Recording'),
                  ]),
                ),
              ),
            ]),
          ),
        ),
        size: const Size(900, 600),
        brightness: b,
      );
      final top = tester.getTopLeft(find.text('Recordings')).dy;
      expect(top, lessThan(100), reason: 'the result sits at $top');
      await shot(tester, 'settings-search-one-result', b);
    });
  }

  test('the settings page uses SettingsContent', () {
    final page =
        File('lib/desktop/pages/desktop_setting_page.dart').readAsStringSync();
    expect(page, contains('SettingsContent('));
  });
}

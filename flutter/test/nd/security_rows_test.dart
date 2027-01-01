// Settings, Security drew password, two-factor, the allowed IPs and IDs,
// the unlock PIN and the number fields with the old controls (Material
// check boxes, radios, a drop-down, text fields with an Apply button) next
// to rows in the new design. Every row is a settings row now, with a
// switch, select, segments or a button at its end. The page needs the
// client core to build, so the first test reads its code, as
// settings_search_test.dart does.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

/// [code] without its comments.
String _withoutComments(String code) =>
    code.split('\n').map((l) => l.replaceFirst(RegExp(r'//.*$'), '')).join('\n');

void main() {
  test('the Security page uses no control of the old design', () {
    final code = _withoutComments(securityPageCode());
    final old = RegExp(r'(?<![A-Za-z])(Checkbox|Radio|_Radio|ComboBox|'
        r'ElevatedButton|TextField|_SubButton|_SubLabeledWidget)\(');
    expect([for (final m in old.allMatches(code)) m[1]], isEmpty);
  });

  Future<void> show(WidgetTester tester, Widget field) async {
    useLanguage('en');
    await pumpScreen(tester, Center(child: field), size: const Size(400, 120));
  }

  bool applyOn(WidgetTester tester) =>
      tester.widget<NdButton>(find.widgetWithText(NdButton, 'Apply')).onPressed !=
      null;

  testWidgets('Apply takes the number once it changed', (tester) async {
    final applied = <String>[];
    await show(
        tester,
        SettingsApplyField(
          value: '21118',
          placeholder: '21118',
          semanticLabel: 'Port',
          inputFormatters: [FilteringTextInputFormatter.digitsOnly],
          onApply: (text) async => applied.add(text),
        ));
    expect(tester.widget<EditableText>(find.byType(EditableText)).controller.text,
        '21118');
    expect(applyOn(tester), isFalse);

    await tester.enterText(find.byType(EditableText), '21200');
    await tester.pump();
    expect(applyOn(tester), isTrue);

    await tester.tap(find.widgetWithText(NdButton, 'Apply'));
    await tester.pumpAndSettle();
    expect(applied, ['21200']);
    expect(applyOn(tester), isFalse);
  });

  testWidgets('a locked page takes no number', (tester) async {
    await show(
        tester,
        SettingsApplyField(
          value: '10',
          placeholder: '10',
          semanticLabel: 'Timeout in minutes',
          enabled: false,
          onApply: (_) async {},
        ));
    final field = tester.widget<NdField>(find.byType(NdField));
    expect(field.enabled, isFalse);
    expect(applyOn(tester), isFalse);
  });
}

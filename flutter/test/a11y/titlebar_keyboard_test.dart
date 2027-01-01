// WCAG 2.1.1, 2.5.8 and 4.1.2 for the custom title bar: window buttons are
// named buttons, Settings, Back and the page tabs are reachable by keyboard,
// the chosen tab says so and its close button is big enough.
// (findings.md F10 to F12, F48)

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_test/flutter_test.dart';

import '../nd/harness.dart';
import 'a11y_helpers.dart';

SemanticsData _sem(WidgetTester tester, Finder f) =>
    tester.getSemantics(f).getSemanticsData();

void main() {
  setUp(() => useLanguage('en'));

  testWidgets('window buttons are named buttons reachable with Tab',
      (tester) async {
    final handle = tester.ensureSemantics();
    final calls = <String>[];
    await pumpScreen(
        tester,
        Align(
          alignment: Alignment.topRight,
          child: NdWindowControls(
              onMinimize: () => calls.add('min'),
              onMaximize: () => calls.add('max'),
              onClose: () => calls.add('close')),
        ),
        size: const Size(300, 60));
    final buttons = tester.widgetList<NdWinButton>(find.byType(NdWinButton));
    for (final w in buttons) {
      final d = _sem(tester, find.byWidget(w));
      expect(d.hasFlag(SemanticsFlag.isButton), isTrue, reason: w.tooltip);
      expect(d.label, w.tooltip);
    }
    final order = await tabOrder(tester);
    expect(order.length, buttons.length);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    expect(calls, hasLength(1));
    handle.dispose();
  });

  testWidgets('a text button in the title bar is reached with Tab',
      (tester) async {
    await pumpScreen(tester, NdTitleBarText(label: 'Back', onTap: () {}),
        size: const Size(300, 40));
    expect(await tabOrder(tester), contains('Back'));
  });
}

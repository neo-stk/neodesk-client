import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/common/widgets/toolbar.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fake_core.dart';

void main() {
  final binding = FakeCore();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  // neodeskapp/neodesk#1168: the decline of a privacy mode click must not
  // close before the person reads it.
  testWidgets(
      'a privacy mode decline shows at once and stays through the session page refresh',
      (tester) async {
    final overlay = OverlayKeyState();
    gFFI.dialogManager.setOverlayState(overlay);
    await tester.pumpWidget(MaterialApp(
      theme: NdTheme.theme(Brightness.light, desktop: true),
      home: Overlay(key: overlay.key),
    ));
    const reason = 'nd-privacy-mode-off-there';

    // The click, and the other side's answer right after it
    togglePrivacyModeTime = DateTime.now();
    gFFI.ffiModel.handleMsgBox({
      'type': 'custom-error',
      'title': 'Privacy mode',
      'text': reason,
      'link': '',
    }, gFFI.sessionId, gFFI.id);
    await tester.pump(const Duration(milliseconds: 100));
    expect(find.text(reason), findsOneWidget, reason: 'not shown at once');

    // The session page refreshes 3 s after the click
    await tester.pump(const Duration(seconds: 3));
    togglePrivacyModeTime =
        DateTime.now().subtract(const Duration(milliseconds: 3200));
    expect(dismissDialogsOnImageReady(gFFI.dialogManager), isTrue);
    await tester.pump();
    expect(find.text(reason), findsOneWidget,
        reason: 'the refresh closed the decline');

    // Until the person closes it
    await tester.tap(find.text('OK'));
    await tester.pumpAndSettle();
    expect(find.text(reason), findsNothing);
  });
}

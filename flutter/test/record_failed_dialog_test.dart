import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  int recordScreenStarts = 0;

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<void> sessionRecordScreen(
      {required SessionID sessionId,
      required bool start,
      dynamic hint}) async {
    if (start) recordScreenStarts++;
  }

  @override
  Future<void> sessionRefresh(
      {required SessionID sessionId, required int display, dynamic hint}) async {}
}

void main() {
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  // Two displays failing at once must share one notice, and a retry that
  // clears the failures must leave nothing stale behind.
  testWidgets(
      'two failed displays show one notice that a retry clears',
      (tester) async {
    final overlay = OverlayKeyState();
    gFFI.dialogManager.setOverlayState(overlay);
    await tester.pumpWidget(MaterialApp(
      theme: NdTheme.theme(Brightness.light, desktop: true),
      home: Overlay(key: overlay.key),
    ));

    gFFI.recordingModel.onRecordFailed(1, 'videos');
    gFFI.recordingModel.onRecordFailed(2, 'videos');
    await tester.pump();

    // One message naming both displays, not one dialog per display.
    expect(find.textContaining('Display 1, 2: Failed'), findsOneWidget);
    expect(find.text('Retry'), findsOneWidget);

    await tester.tap(find.text('Retry'));
    await tester.pumpAndSettle();

    expect(gFFI.recordingModel.failedDisplays, isEmpty);
    expect(find.textContaining('Failed'), findsNothing);
    expect(binding.recordScreenStarts, 1);
  });
}

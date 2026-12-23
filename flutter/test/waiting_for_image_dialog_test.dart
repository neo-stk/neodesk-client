import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  int osPasswordRequests = 0;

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
  Future<void> sessionOnWaitingForImageDialogShow(
      {required SessionID sessionId, dynamic hint}) async {}

  @override
  Future<String?> sessionGetViewStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  Future<String?> sessionGetScrollStyle(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  Future<int?> sessionGetEdgeScrollEdgeThickness(
          {required SessionID sessionId, dynamic hint}) async =>
      null;

  @override
  Future<void> sessionInputOsPassword(
      {required SessionID sessionId,
      required String value,
      dynamic hint}) async {
    osPasswordRequests++;
  }
}

void main() {
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  // A reconnect to an already selected Windows session reports the wait twice.
  testWidgets('a repeated wait shows one dialog until the first frame',
      (tester) async {
    final overlay = OverlayKeyState();
    gFFI.dialogManager.setOverlayState(overlay);
    await tester.pumpWidget(MaterialApp(
      theme: NdTheme.theme(Brightness.light, desktop: true),
      home: Overlay(key: overlay.key),
    ));
    final model = gFFI.ffiModel;
    model.waitForFirstImage.value = true;
    for (var i = 0; i < 2; i++) {
      model.showConnectedWaitingForImage(gFFI.dialogManager, gFFI.sessionId,
          'success', 'Successful', kMsgboxTextWaitingForImage);
    }
    await tester.pump();
    expect(find.text(kMsgboxTextWaitingForImage), findsOneWidget);

    await gFFI.onEvent2UIRgba();
    await tester.pump(const Duration(seconds: 2));
    expect(find.text(kMsgboxTextWaitingForImage), findsNothing);
    expect(binding.osPasswordRequests, 0);
  });
}

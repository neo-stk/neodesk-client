// The first start names a console on plain HTTP before it joins, also when
// the invite is a bare code and the address typed next to it starts with
// http://. That join went ahead without the warning that a full link, the
// Join a server dialog and the installer show.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show globalKey, translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'fixtures.dart';
import 'harness.dart';

Future<FakeOnboardingService> _firstStart(WidgetTester tester) async {
  useLanguage('en');
  await loadNdFonts();
  tester.view.physicalSize = mainSize;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  final svc = FakeOnboardingService();
  await tester.pumpWidget(GetMaterialApp(
    navigatorKey: globalKey,
    theme: NdTheme.theme(Brightness.light, desktop: true),
    home: Scaffold(body: FirstStartView(service: svc, onSetUpByHand: () {})),
  ));
  await tester.pumpAndSettle();
  return svc;
}

Finder _fields() => find.descendant(
    of: find.byType(FirstStartView), matching: find.byType(EditableText));

Future<void> _type(WidgetTester tester, String code, String server) async {
  await tester.enterText(_fields().first, code);
  await tester.pump();
  await tester.enterText(_fields().at(1), server);
  await tester.pump();
  await tester.tap(find.text('Continue'));
  await tester.pumpAndSettle();
}

String _warning(String host) => tr('nd-invite-insecure', [host]);

void main() {
  testWidgets('a code with an http:// server asks before it joins',
      (tester) async {
    final svc = await _firstStart(tester);
    await _type(tester, 'K7Q4-M2XD', 'http://192.168.1.5:3375');
    expect(find.text(_warning('192.168.1.5:3375')), findsOneWidget);
    expect(svc.calls, isEmpty);
    await tester.tap(find.text(tr('nd-continue-anyway')));
    await tester.pump();
    expect(svc.calls, ['redeemJoin:http://192.168.1.5:3375/join/K7Q4-M2XD']);
    await tester.pump(const Duration(seconds: 3));
    await tester.pumpAndSettle();
  });

  testWidgets('a code with an https:// or bare server joins at once',
      (tester) async {
    final svc = await _firstStart(tester);
    await _type(tester, 'K7Q4-M2XD', 'desk.example.com');
    expect(find.textContaining("doesn't use a secure connection"), findsNothing);
    expect(svc.calls, ['redeemJoin:https://desk.example.com/join/K7Q4-M2XD']);
    await tester.pump(const Duration(seconds: 3));
    await tester.pumpAndSettle();
  });

  testWidgets('changing the server takes the warning away', (tester) async {
    final svc = await _firstStart(tester);
    await _type(tester, 'K7Q4-M2XD', 'http://192.168.1.5:3375');
    expect(find.text(_warning('192.168.1.5:3375')), findsOneWidget);
    await tester.enterText(_fields().at(1), 'https://desk.example.com');
    await tester.pump();
    expect(find.text(_warning('192.168.1.5:3375')), findsNothing);
    expect(svc.calls, isEmpty);
  });

  testWidgets('a pasted invite gets a warning of its own', (tester) async {
    final svc = await _firstStart(tester);
    await _type(tester, 'K7Q4-M2XD', 'http://192.168.1.5:3375');
    expect(find.text(_warning('192.168.1.5:3375')), findsOneWidget);
    mockClipboard(tester, 'http://192.168.1.6:3375/join/K7Q4M2XD');
    await tester.tap(find.text(translate('Paste')));
    await tester.pumpAndSettle();
    expect(find.text(tr('nd-continue-anyway')), findsNothing);
    await tester.tap(find.text('Continue'));
    await tester.pumpAndSettle();
    expect(find.text(_warning('192.168.1.6:3375')), findsOneWidget);
    expect(svc.calls, isEmpty);
  });

  testWidgets('a server address that makes no invite is not joined',
      (tester) async {
    final svc = await _firstStart(tester);
    await _type(tester, 'K7Q4-M2XD', 'http:///192.168.1.5:3375');
    expect(svc.calls, isEmpty);
    expect(find.text(tr('nd-home-support-setup-error-address')),
        findsOneWidget);
  });
}

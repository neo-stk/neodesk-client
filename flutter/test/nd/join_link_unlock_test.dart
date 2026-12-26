// A neodesk://join link (an invite opened on the computer) moved an
// installed computer that already had a server to the link's server after
// the app's question, without the Unlock the Server page asks for to change
// it. Now the question asks for Unlock first in that case. A link to the
// server the computer is on, a computer without a server and a client that
// runs without installing ask as before. Try another code after a failed
// join goes through the same question, in Desktop and in the Companion.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show globalKey;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/companion/companion_setup.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'fixtures.dart';
import 'harness.dart';

const _link = 'neodesk://join/desk.fernhill.example/K7Q4-M2XD';
const _unlockText = 'This computer is on the server 10.0.0.5:21116. '
    'Joining desk.fernhill.example instead needs administrator rights or your PIN.';
const _joinText = 'This computer joins the server desk.fernhill.example. '
    'The people who run it can then help you on this computer.';

Future<void> _app(WidgetTester tester) async {
  useLanguage('en');
  await loadNdFonts();
  tester.view.physicalSize = mainSize;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(GetMaterialApp(
    navigatorKey: globalKey,
    theme: NdTheme.theme(Brightness.light, desktop: true),
    home: const Scaffold(body: SizedBox()),
  ));
  await tester.pumpAndSettle();
  // The link brings the window to the front first.
  tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('window_manager'), (_) async => null);
  addTearDown(() => tester.binding.defaultBinaryMessenger
      .setMockMethodCallHandler(const MethodChannel('window_manager'), null));
}

/// Opens [_link] on a computer as [facts] says; [unlocks] says whether the
/// Unlock works. Returns the links that went on to the join and the times
/// Unlock was asked.
Future<({List<String> joined, List<int> unlockAsked, Future<void> done})>
    _open(WidgetTester tester, JoinLinkFacts facts,
        {bool unlocks = true}) async {
  await _app(tester);
  final joined = <String>[];
  final asked = <int>[];
  final done = confirmOnboardingLink(_link, joined.add,
      facts: () async => facts, unlock: (onUnlock) async {
    asked.add(1);
    if (unlocks) onUnlock();
  });
  await tester.pumpAndSettle();
  return (joined: joined, unlockAsked: asked, done: done);
}

void main() {
  test('only another server on an installed computer needs Unlock', () {
    const onServer =
        JoinLinkFacts(installed: true, currentServer: '10.0.0.5:21116');
    expect(onServer.needsUnlock('desk.fernhill.example'), isTrue);
    expect(onServer.needsUnlock('10.0.0.5:3375'), isFalse);
    const firstSetup = JoinLinkFacts(installed: true, currentServer: '');
    expect(firstSetup.needsUnlock('desk.fernhill.example'), isFalse);
    const portable =
        JoinLinkFacts(installed: false, currentServer: '10.0.0.5:21116');
    expect(portable.needsUnlock('desk.fernhill.example'), isFalse);
  });

  const onServer =
      JoinLinkFacts(installed: true, currentServer: '10.0.0.5:21116');

  testWidgets('a link to another server joins only after Unlock',
      (tester) async {
    final r = await _open(tester, onServer);
    expect(find.text('Join desk.fernhill.example?'), findsOneWidget);
    expect(find.text(_unlockText), findsOneWidget);
    expect(find.widgetWithText(NdButton, 'Join'), findsNothing);
    expect(r.joined, isEmpty);

    await tester.tap(find.widgetWithText(NdButton, 'Unlock'));
    await tester.pumpAndSettle();
    await r.done;
    expect(r.unlockAsked, hasLength(1));
    expect(r.joined, [_link]);
  });

  testWidgets('without Unlock the link joins nothing', (tester) async {
    final r = await _open(tester, onServer, unlocks: false);
    await tester.tap(find.widgetWithText(NdButton, 'Unlock'));
    await tester.pumpAndSettle();
    await r.done;
    expect(r.unlockAsked, hasLength(1));
    expect(r.joined, isEmpty);
  });

  testWidgets('Cancel asks for no Unlock', (tester) async {
    final r = await _open(tester, onServer);
    await tester.tap(find.widgetWithText(NdButton, 'Cancel'));
    await tester.pumpAndSettle();
    await r.done;
    expect(r.unlockAsked, isEmpty);
    expect(r.joined, isEmpty);
  });

  for (final (what, facts) in [
    ('the first setup', const JoinLinkFacts(installed: true, currentServer: '')),
    (
      'the server the computer is on',
      const JoinLinkFacts(
          installed: true, currentServer: 'desk.fernhill.example:21116')
    ),
    (
      'a client that runs without installing',
      const JoinLinkFacts(installed: false, currentServer: '10.0.0.5:21116')
    ),
  ]) {
    testWidgets('$what joins after the question, without Unlock',
        (tester) async {
      final r = await _open(tester, facts);
      expect(find.text(_joinText), findsOneWidget);
      await tester.tap(find.widgetWithText(NdButton, 'Join'));
      await tester.pumpAndSettle();
      await r.done;
      expect(r.joined, [_link]);
      expect(r.unlockAsked, isEmpty);
    });
  }

  testWidgets('a change of server from Try another code waits for Unlock',
      (tester) async {
    await _app(tester);
    final calls = <String>[];
    var unlocked = 0;
    Future<void> guard(String host, Future<void> Function() join) {
      calls.add('guard:$host');
      return guardServerChange(host, join,
          facts: () async => onServer, unlock: (onUnlock) async {
        unlocked++;
        onUnlock();
      });
    }

    final done = guard('desk.fernhill.example', () async => calls.add('join'));
    await tester.pumpAndSettle();
    expect(find.text(_unlockText), findsOneWidget);
    expect(calls, ['guard:desk.fernhill.example']);
    await tester.tap(find.widgetWithText(NdButton, 'Unlock'));
    await tester.pumpAndSettle();
    await done;
    expect(unlocked, 1);
    expect(calls, ['guard:desk.fernhill.example', 'join']);

    // The Companion on Windows: the question, and the join asks for the
    // administrator itself.
    calls.clear();
    final move = guardServerChange(
        'desk.fernhill.example', () async => calls.add('join'),
        facts: () async => const JoinLinkFacts(
            installed: true,
            currentServer: '10.0.0.5:21116',
            byAdministrator: true),
        unlock: (_) async => unlocked++);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(NdButton, 'Join'));
    await tester.pumpAndSettle();
    await move;
    expect(unlocked, 1);
    expect(calls, ['join']);

    // The server it is on: no question.
    calls.clear();
    await guard('10.0.0.5', () async => calls.add('join'));
    await tester.pumpAndSettle();
    expect(find.text(_unlockText), findsNothing);
    expect(calls, ['guard:10.0.0.5', 'join']);
  });

  for (final companion in [false, true]) {
    testWidgets(
        'Try another code ${companion ? 'in the Companion ' : ''}'
        'joins through the guard', (tester) async {
      useLanguage('en');
      BrandingModel.readOption = (_) => '';
      await loadNdFonts();
      final svc = FakeOnboardingService(const OnboardingState(
          phase: OnboardingPhase.joinFailed,
          server: 'desk.fernhill.example',
          errorKind: OnboardingError.expired,
          link: 'https://desk.fernhill.example/join/7KQ4-M2XD'));
      final guarded = <String>[];
      Future<void> guard(String host, Future<void> Function() join) async =>
          guarded.add(host);
      await pumpScreen(
          tester,
          companion
              ? CompanionSetup(
                  service: svc, guardJoin: guard, child: const SizedBox())
              : mainWindow(OnboardingFlow(
                  service: svc,
                  onFinished: () {},
                  onSetUpByHand: () {},
                  guardJoin: guard)),
          size: companion ? const Size(440, 640) : mainSize);
      await tester.pump();
      await tester.tap(companion
          ? find.byKey(const ValueKey('rcv-setup-try-another'))
          : find.text('Try another code'));
      await tester.pump();
      await tester.pump();
      final server = companion
          ? find.descendant(
              of: find.byKey(const ValueKey('rcv-setup-server')),
              matching: find.byType(TextField))
          : find.byType(TextField).at(1);
      await tester.enterText(server, 'desk2.example.com');
      await tester.pump();
      await tester.tap(companion
          ? find.byKey(const ValueKey('rcv-setup-continue'))
          : find.widgetWithText(NdButton, 'Continue'));
      await tester.pump();
      expect(guarded, ['desk2.example.com']);
      expect(svc.calls.where((c) => c.startsWith('redeemJoin')), isEmpty);
    });
  }
}

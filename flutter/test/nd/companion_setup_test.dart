// Setting the Companion up: a Companion without a server opens on the
// invite of the person's support team instead of a home that can't reach
// anyone, shows the join and its end, and then its home. One that has a
// server never sees it. With ND_SHOTS_DIR set it writes the screenshots of
// the pull request.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart'
    show NdTitleBar, NdTitleBrand, NdWindowControls, NdWindowFrame, tr;
import 'package:flutter_hbb/companion/companion_setup.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

/// The Companion's window as it opens: portrait.
const companionSetupSize = Size(440, 640);

const _home = ValueKey('rcv-home');
const _invite = ValueKey('rcv-setup-invite');
const _server = ValueKey('rcv-setup-server');
const _continue = ValueKey('rcv-setup-continue');
const _anyway = ValueKey('rcv-setup-anyway');
const _link = 'https://help.fernhill.example/join/7KQ4M2XD';

const _joined = OnboardingState(
    phase: OnboardingPhase.joined,
    server: fernServer,
    company: fernCompany,
    deviceName: 'Reception PC',
    folder: 'Front desk',
    deviceId: '418205739');

/// The setup in the Companion's window, with the home behind it.
Widget companionSetupScreen(OnboardingService service,
        {VoidCallback? onJoined, Future<void> Function()? onAllow}) =>
    NdWindowFrame(
      titleBar: NdTitleBar(
        height: 36,
        brand: const NdTitleBrand(title: 'NeoDesk Companion'),
        controls: NdWindowControls(
            height: 36, onMinimize: () {}, onMaximize: () {}, onClose: () {}),
      ),
      child: CompanionSetup(
        service: service,
        logo: fernLogo(),
        onJoined: onJoined,
        onAllow: onAllow ?? () async {},
        // A Companion without a server: Try another code joins at once.
        guardJoin: (host, join) => join(),
        child: const Center(child: Text('home', key: _home)),
      ),
    );

/// The end of the setup: the computer is connected to Fernhill IT, whose server
/// [waits] for an administrator when an invite's setup file installed the app.
Widget companionSetupDoneScreen({bool waits = false}) => companionSetupScreen(
    FakeOnboardingService(_joined.copyWith(phase: OnboardingPhase.joining))
      ..stepDelay = Duration.zero
      ..emitLater(_joined.copyWith(waitsForAdministrator: waits)));

extension on FakeOnboardingService {
  /// Emits once the screen listens.
  void emitLater(OnboardingState s) =>
      WidgetsBinding.instance.addPostFrameCallback((_) => emit(s));
}

/// The core of a computer that has a server: it still has it after a join
/// that failed.
class _OnServer extends FakeOnboardingService {
  _OnServer() : super(_joined);

  @override
  void dismissFailedJoin() {
    calls.add('dismissFailedJoin');
    emit(_joined);
  }
}

Future<void> _type(WidgetTester tester, Key field, String text) async {
  await tester.enterText(
      find.descendant(of: find.byKey(field), matching: find.byType(TextField)),
      text);
  await tester.pump();
}

/// Lets a fake join run through its steps.
Future<void> _join(WidgetTester tester) async {
  for (var i = 0; i < 5; i++) {
    await tester.pump(const Duration(milliseconds: 700));
  }
}

void main() {
  setUpAll(loadNdFonts);

  testWidgets(
      'a Companion without a server opens on the invite, joins with it and shows its home after Done',
      (tester) async {
    final service = FakeOnboardingService();
    var joined = 0;
    await pumpScreen(tester,
        companionSetupScreen(service, onJoined: () => joined++),
        size: companionSetupSize);
    await tester.pump();
    expect(find.byKey(_home), findsNothing);
    expect(find.text(tr('nd-rcv-setup-title')), findsOneWidget);
    // Nothing to continue with yet
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, isEmpty);

    await _type(tester, _invite, _link);
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, ['redeemJoin:$_link']);
    expect(find.byKey(_home), findsNothing);
    expect(find.text(tr('nd-join-progress-title', [fernServer])),
        findsOneWidget);

    await _join(tester);
    expect(joined, 1);
    expect(find.byKey(_home), findsNothing,
        reason: 'the end of the join shows before the home');
    expect(find.text(tr('nd-join-done-title', [fernServer])), findsOneWidget);
    expect(find.text(tr('nd-rcv-setup-done-lead', [fernServer])),
        findsOneWidget);

    await tester.tap(find.byKey(const ValueKey('rcv-setup-done')));
    await tester.pump();
    expect(service.calls, contains('dismissJoined'));
    expect(find.byKey(_home), findsOneWidget);
    expect(find.text(tr('nd-rcv-setup-title')), findsNothing);
  });

  testWidgets('a Companion that has its server opens on its home',
      (tester) async {
    final service = FakeOnboardingService(_joined);
    var joined = 0;
    await pumpScreen(tester,
        companionSetupScreen(service, onJoined: () => joined++),
        size: companionSetupSize);
    await tester.pump();
    expect(find.byKey(_home), findsOneWidget);
    expect(find.text(tr('nd-rcv-setup-title')), findsNothing);
    // A support session's end leaves it at home too
    service.dismissSupport();
    await tester.pump();
    expect(find.byKey(_home), findsOneWidget);
    expect(joined, 0);
  });

  testWidgets('a bare code asks for the server address and joins there',
      (tester) async {
    final service = FakeOnboardingService();
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    expect(find.byKey(_server), findsNothing);
    await _type(tester, _invite, '7KQ4-M2XD');
    expect(find.byKey(_server), findsOneWidget);
    // Not without the address
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, isEmpty);
    await _type(tester, _server, 'help.fernhill.example');
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls,
        ['redeemJoin:https://help.fernhill.example/join/7KQ4-M2XD']);
    await _join(tester);
  });

  testWidgets(
      'a failed join says why and takes another code, without a hand setup',
      (tester) async {
    final service = FakeOnboardingService()
      ..nextJoinError = OnboardingError.expired;
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, _link);
    await tester.tap(find.byKey(_continue));
    await _join(tester);
    expect(find.text(tr('nd-join-failed-title')), findsOneWidget);
    expect(find.text(tr('nd-join-failed-lead-expired')), findsOneWidget);
    expect(find.text(tr('nd-set-up-by-hand')), findsNothing);
    expect(find.byKey(_home), findsNothing);

    await tester.tap(find.byKey(const ValueKey('rcv-setup-try-another')));
    await tester.pump();
    expect(find.text(tr('nd-rcv-setup-title')), findsOneWidget);
    service.nextJoinError = null;
    await _type(tester, _invite, _link);
    await tester.tap(find.byKey(_continue));
    await _join(tester);
    expect(find.text(tr('nd-join-done-title', [fernServer])), findsOneWidget);
  });

  testWidgets('an unreachable server can be tried again with the same invite',
      (tester) async {
    final service = FakeOnboardingService()
      ..nextJoinError = OnboardingError.unreachable;
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, _link);
    await tester.tap(find.byKey(_continue));
    await _join(tester);
    service.nextJoinError = null;
    await tester.tap(find.byKey(const ValueKey('rcv-setup-try-again')));
    await _join(tester);
    expect(service.current.phase, OnboardingPhase.joined);
  });

  testWidgets('a move that fails leads back to the home', (tester) async {
    final service = _OnServer()..nextJoinError = OnboardingError.noRights;
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    expect(find.byKey(_home), findsOneWidget);
    unawaited(service.redeemJoin(_link));
    await _join(tester);
    expect(
        find.text("Couldn't get administrator rights. Try again, and choose Yes "
            'when Windows asks.'),
        findsOneWidget);
    expect(find.byKey(const ValueKey('rcv-setup-try-again')), findsOneWidget);

    // Also from Try another code
    await tester.tap(find.byKey(const ValueKey('rcv-setup-try-another')));
    await tester.pumpAndSettle();
    expect(find.byKey(_invite), findsOneWidget);
    await tester.tap(find.byKey(const ValueKey('rcv-setup-leave')));
    await tester.pumpAndSettle();
    expect(service.calls.last, 'dismissFailedJoin');
    expect(find.byKey(_home), findsOneWidget);
  });

  testWidgets('the end of the setup says what an administrator has to allow',
      (tester) async {
    var asked = 0;
    final service = FakeOnboardingService();
    await pumpScreen(tester,
        companionSetupScreen(service, onAllow: () async => asked++),
        size: companionSetupSize);
    await tester.pump();
    Future<void> show(bool waits) async {
      service.emit(OnboardingState(
          phase: OnboardingPhase.joined,
          server: fernServer,
          waitsForAdministrator: waits));
      await tester.runAsync(
          () => Future<void>.delayed(const Duration(milliseconds: 10)));
      await tester.pump();
    }

    await show(true);
    expect(find.text(tr('nd-rcv-waits')), findsOneWidget);
    await tester.tap(find.byKey(const ValueKey('rcv-waits-allow')));
    await tester.pump();
    expect(asked, 1);
    await show(false);
    expect(find.text(tr('nd-rcv-waits')), findsNothing);
    expect(find.byKey(const ValueKey('rcv-setup-done')), findsOneWidget);
  });

  testWidgets('the end of the setup shows no ID', (tester) async {
    await pumpScreen(tester, companionSetupDoneScreen(),
        size: companionSetupSize);
    await tester.pump();
    await tester.pump();
    expect(find.text(tr('nd-join-done-title', [fernCompany])), findsOneWidget);
    expect(find.text('Reception PC'), findsOneWidget);
    expect(find.text(fernServer), findsOneWidget);
    expect(find.text(tr('nd-fact-id')), findsNothing);
    expect(find.textContaining('418'), findsNothing);
  });

  testWidgets('a plain HTTP invite is joined only after Continue anyway',
      (tester) async {
    final service = FakeOnboardingService();
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, 'http://10.0.0.5:3375/join/7KQ4M2XD');
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, isEmpty);
    expect(find.text(translate('Continue')), findsNothing);
    await tester.tap(find.byKey(const ValueKey('rcv-setup-anyway')));
    await tester.pump();
    expect(service.calls, ['redeemJoin:http://10.0.0.5:3375/join/7KQ4M2XD']);
    await _join(tester);
  });

  testWidgets(
      'a code for a server on plain HTTP is joined only after Continue anyway',
      (tester) async {
    final service = FakeOnboardingService();
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, '7KQ4-M2XD');
    await _type(tester, _server, 'http://10.0.0.5:3375');
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, isEmpty);
    expect(find.text(tr('nd-invite-insecure', ['10.0.0.5:3375'])),
        findsOneWidget);
    await tester.tap(find.byKey(_anyway));
    await tester.pump();
    expect(service.calls, ['redeemJoin:http://10.0.0.5:3375/join/7KQ4-M2XD']);
    await _join(tester);
  });

  testWidgets('another server takes the plain HTTP warning away',
      (tester) async {
    final service = FakeOnboardingService();
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, '7KQ4-M2XD');
    await _type(tester, _server, 'http://10.0.0.5:3375');
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(find.byKey(_anyway), findsOneWidget);
    await _type(tester, _server, 'http://10.0.0.6:3375');
    expect(find.byKey(_anyway), findsNothing);

    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(find.byKey(_anyway), findsOneWidget);
    mockClipboard(tester, 'http://10.0.0.7:3375/join/7KQ4M2XD');
    await tester.tap(find.text(translate('Paste')));
    await tester.pump();
    expect(find.byKey(_anyway), findsNothing);
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(find.text(tr('nd-invite-insecure', ['10.0.0.7:3375'])),
        findsOneWidget);
    expect(service.calls, isEmpty);
  });

  testWidgets('a server address that makes no invite is not joined',
      (tester) async {
    final service = FakeOnboardingService();
    await pumpScreen(tester, companionSetupScreen(service),
        size: companionSetupSize);
    await tester.pump();
    await _type(tester, _invite, '7KQ4-M2XD');
    await _type(tester, _server, 'http:///10.0.0.5:3375');
    await tester.tap(find.byKey(_continue));
    await tester.pump();
    expect(service.calls, isEmpty);
    expect(find.text(tr('nd-home-support-setup-error-address')),
        findsOneWidget);
  });

  group('screenshots', () {
    forBothThemes('setup', (tester, b) async {
      await pumpScreen(tester, companionSetupScreen(FakeOnboardingService()),
          size: companionSetupSize, brightness: b);
      await tester.pump();
      await shot(tester, 'companion-setup', b);
    });

    forBothThemes('setup with a code', (tester, b) async {
      await pumpScreen(tester, companionSetupScreen(FakeOnboardingService()),
          size: companionSetupSize, brightness: b);
      await tester.pump();
      await _type(tester, _invite, '7KQ4-M2XD');
      await shot(tester, 'companion-setup-code', b);
    });

    forBothThemes('setup joining', (tester, b) async {
      await pumpScreen(
          tester,
          companionSetupScreen(FakeOnboardingService(
              _joined.copyWith(phase: OnboardingPhase.joining, joinStep: 1))),
          size: companionSetupSize,
          brightness: b,
          accent: fernAccent);
      await tester.pump();
      await shot(tester, 'companion-setup-joining', b);
    });

    forBothThemes('setup done', (tester, b) async {
      await pumpScreen(tester, companionSetupDoneScreen(),
          size: companionSetupSize, brightness: b, accent: fernAccent);
      await tester.pump();
      await tester.pump();
      await shot(tester, 'companion-setup-done', b);
    });

    forBothThemes('setup done, the server waits', (tester, b) async {
      await pumpScreen(tester, companionSetupDoneScreen(waits: true),
          size: companionSetupSize, brightness: b, accent: fernAccent);
      await tester.pump();
      await tester.pump();
      await shot(tester, 'companion-setup-waits', b);
    });
  });
}

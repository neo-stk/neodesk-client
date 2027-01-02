// The host of the support link stands next to the company's name on every
// quick support screen, so the person can see which server they talk to
// whatever the branding says; the Companion's title bar does the same with
// its server's host. With ND_SHOTS_DIR set the test writes the pull
// request's screenshots.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/quick_support_view.dart';
import 'package:flutter_hbb/companion/companion_app.dart' show companionServerHost;
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

const _qsSize = Size(480, 720);

const _base = OnboardingState(
  phase: OnboardingPhase.supportConsent,
  server: fernServer,
  company: fernCompany,
  supporterName: 'Mara Jensen',
);

Widget _qs(OnboardingState s) => NdWindowFrame(
      titleBar: NdTitleBar(
        height: 36,
        brand: NdTitleBrand(title: tr('nd-qs-window-title')),
        controls:
            NdWindowControls(onMinimize: () {}, onClose: () {}, height: 36),
      ),
      child: QuickSupportView(
        state: s,
        logo: fernLogo(),
        onAllow: (_) {},
        onDecline: () {},
        onCancel: () {},
        onClose: () {},
        onRetry: () {},
        onInstallCompanion: () {},
      ),
    );

void main() {
  // The window's texts are made before pumpScreen: the language first
  setUp(() => useLanguage('en'));
  final phases = {
    'connecting': _base.copyWith(phase: OnboardingPhase.supportConnecting),
    'consent': _base,
    'waiting': _base.copyWith(phase: OnboardingPhase.supportWaiting),
    'asking': _base.copyWith(
        phase: OnboardingPhase.supportWaiting, asking: 'Mara Jensen'),
    'in session': _base.copyWith(phase: OnboardingPhase.supportInSession),
    'ended': _base.copyWith(phase: OnboardingPhase.supportEnded),
    'declined':
        _base.copyWith(phase: OnboardingPhase.supportEnded, declined: true),
    'keep the app':
        _base.copyWith(phase: OnboardingPhase.supportEnded, offerCompanion: true),
    'expired': _base.copyWith(phase: OnboardingPhase.supportExpired),
    'offline': _base.copyWith(
        phase: OnboardingPhase.supportWaiting,
        errorKind: OnboardingError.unreachable),
  };

  for (final e in phases.entries) {
    testWidgets('the ${e.key} screen names the link\'s host by the company',
        (tester) async {
      await pumpScreen(tester, _qs(e.value), size: _qsSize);
      expect(find.text(fernCompany), findsOneWidget);
      expect(find.text(fernServer), findsOneWidget,
          reason: 'the host stands next to the company');
      expect(find.bySemanticsLabel(tr('nd-qs-origin', [fernServer])),
          findsOneWidget);
      // Above the screen's own content, in one row with the company
      final company = tester.getRect(find.text(fernCompany));
      final host = tester.getRect(find.text(fernServer));
      expect((host.center.dy - company.center.dy).abs(), lessThan(8));
      expect(host.left, greaterThan(company.right));
    });
  }

  testWidgets('without a company the host stands alone', (tester) async {
    await pumpScreen(
        tester,
        _qs(const OnboardingState(
            phase: OnboardingPhase.supportWaiting,
            server: fernServer,
            supporterName: 'Mara Jensen')),
        size: _qsSize);
    expect(find.text(tr('nd-qs-origin', [fernServer])), findsOneWidget);
  });

  testWidgets('the host comes from the link, not the branding',
      (tester) async {
    await pumpScreen(
        tester,
        _qs(_base.copyWith(
            phase: OnboardingPhase.supportWaiting,
            server: 'evil.example',
            company: 'Your Bank')),
        size: _qsSize);
    expect(find.text('evil.example'), findsOneWidget);
    expect(find.text(fernServer), findsNothing);
  });

  forBothThemes('the waiting screen with the host', (tester, b) async {
    await pumpScreen(
        tester, _qs(_base.copyWith(phase: OnboardingPhase.supportWaiting)),
        size: _qsSize, brightness: b);
    expect(find.text(fernServer), findsOneWidget);
    await shot(tester, 'qs-host-waiting', b);
  });

  test('the Companion names its server by its console, else its ID server', () {
    expect(companionServerHost('https://desk.fernhill-it.de:3375', 'x'),
        'desk.fernhill-it.de');
    expect(companionServerHost('', 'rs.fernhill-it.de:21116'),
        'rs.fernhill-it.de');
  });

  testWidgets('the Companion\'s title bar shows the host by the company',
      (tester) async {
    await pumpScreen(
        tester,
        NdTitleBar(
          height: 36,
          brand: NdTitleBrand(
              serverName: fernCompany,
              serverHost: fernServer,
              serverLogo: fernLogo()),
          controls:
              NdWindowControls(onMinimize: () {}, onClose: () {}, height: 36),
        ),
        size: const Size(640, 36));
    expect(find.text(fernCompany), findsOneWidget);
    expect(find.text(fernServer), findsOneWidget);
  });
}

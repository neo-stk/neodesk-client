// A join that failed for a wrong, expired or used code: the advice to ask
// for a new invite shows once (the core's sentence in the notice already
// gives it), and Try another code keeps the typed code and server address
// instead of emptying both, on the first start and in the Companion.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/companion/companion_setup.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart'
    show onboardingErrorText;
import 'package:flutter_hbb/onboarding/joining_view.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

/// What the core says for a code the server doesn't know, an expired or a
/// used one (src/onboard/http.rs, nd-join-error-expired).
const _coreExpired = 'This link is wrong, was already used or has expired. '
    'Ask the person who sent it for a new one.';

/// A failed join of the code 7KQ4-M2XD typed with the server address.
OnboardingState _failed(String link) => OnboardingState(
    phase: OnboardingPhase.joinFailed,
    server: InviteInput.parse(link).host,
    errorKind: OnboardingError.expired,
    error: _coreExpired,
    link: link);

/// Every text on the screen.
List<String> _texts(WidgetTester tester) => tester
    .widgetList<RichText>(find.byType(RichText))
    .map((t) => t.text.toPlainText())
    .toList();

/// The text of the TextField under [key], or the [index]th TextField.
String _field(WidgetTester tester, {Key? key, int index = 0}) {
  final f = key == null
      ? find.byType(TextField).at(index)
      : find.descendant(of: find.byKey(key), matching: find.byType(TextField));
  return tester.widget<TextField>(f).controller!.text;
}

void main() {
  setUpAll(loadNdFonts);
  setUp(() {
    useLanguage('en');
    // The flow's branding reads no options in a test.
    BrandingModel.readOption = (_) => '';
  });

  testWidgets('a wrong code asks for a new invite once', (tester) async {
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: _failed('https://$joinServer/join/7KQ4-M2XD'),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {})),
        size: mainSize);
    expect(find.textContaining('for a new one'), findsOneWidget);
    expect(
        joinFailedNext(_failed('https://$joinServer/join/7KQ4-M2XD')), isNull);
    // Without the core's sentence the screen still says what to do.
    expect(
        joinFailedNext(const OnboardingState(
            phase: OnboardingPhase.joinFailed,
            errorKind: OnboardingError.expired)),
        contains('for a new one'));
  });

  for (final (link, server) in [
    ('https://$joinServer/join/7KQ4-M2XD', joinServer),
    ('http://10.10.10.74:5000/join/7KQ4-M2XD', 'http://10.10.10.74:5000'),
  ]) {
    testWidgets('Try another code keeps the code and $server', (tester) async {
      final svc = FakeOnboardingService(_failed(link));
      await pumpScreen(
          tester,
          mainWindow(OnboardingFlow(
              service: svc, onFinished: () {}, onSetUpByHand: () {})),
          size: mainSize);
      await tester.tap(find.text('Try another code'));
      await tester.pump();
      await tester.pump();
      expect(find.text('Set up NeoDesk'), findsOneWidget);
      expect(_field(tester, index: 0), '7KQ4-M2XD');
      expect(_field(tester, index: 1), server);
      // The code is selected, so the next code typed replaces it.
      final code = tester
          .widget<TextField>(find.byType(TextField).first)
          .controller!
          .selection;
      expect((code.start, code.end), (0, 9));
    });
  }

  testWidgets('Try another code in the Companion keeps code and server',
      (tester) async {
    final svc =
        FakeOnboardingService(_failed('https://$joinServer/join/7KQ4-M2XD'));
    await pumpScreen(
        tester, CompanionSetup(service: svc, child: const SizedBox()),
        size: const Size(440, 640));
    await tester.pump();
    expect(find.textContaining('for a new one'), findsOneWidget);
    await tester.tap(find.byKey(const ValueKey('rcv-setup-try-another')));
    await tester.pump();
    await tester.pump();
    expect(
        _field(tester, key: const ValueKey('rcv-setup-invite')), '7KQ4-M2XD');
    expect(_field(tester, key: const ValueKey('rcv-setup-server')), joinServer);
  });

  // The server answers the same for a code it doesn't know, a used and an
  // expired one (invalid_or_expired), so no text the screens show for that
  // answer may name only one of them: every text that says "expired" also
  // says "wrong" and "used", on the first start, in the Companion, under
  // the code field and in the core's sentence.
  for (final (lang, words) in [
    ('en', ['wrong', 'used', 'expired']),
    ('de', ['falsch', 'benutzt', 'abgelaufen']),
  ]) {
    void namesAllThree(Iterable<String> texts) {
      final about = texts.where((t) => t.contains(words.last)).toList();
      expect(about, isNotEmpty);
      for (final t in about) {
        for (final w in words) {
          expect(t, contains(w));
        }
      }
    }

    testWidgets('a wrong, used or expired code is named as all three ($lang)',
        (tester) async {
      final core = langTable(lang)['nd-join-error-expired']!;
      final state = _failed('https://$joinServer/join/7KQ4-M2XD')
          .copyWith(error: core);
      await pumpScreen(
          tester,
          mainWindow(JoiningView(
              state: state,
              onDone: () {},
              onTryAnother: () {},
              onSetUpByHand: () {})),
          size: mainSize,
          lang: lang);
      namesAllThree(_texts(tester));

      await pumpScreen(
          tester, CompanionSetup(
              service: FakeOnboardingService(state), child: const SizedBox()),
          size: const Size(440, 640),
          lang: lang);
      await tester.pump();
      namesAllThree(_texts(tester));

      namesAllThree([
        onboardingErrorText(OnboardingError.expired, joinServer),
        // Without the core's sentence the notice names the reason itself.
        joinFailedNotice(const OnboardingState(
            phase: OnboardingPhase.joinFailed,
            server: joinServer,
            errorKind: OnboardingError.expired)),
      ]);
    });
  }
}

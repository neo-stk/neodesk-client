import 'package:flutter/material.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart';
import 'package:flutter_hbb/onboarding/joining_view.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/onboarding_service_ffi.dart';
import 'package:flutter_hbb/onboarding/setup_by_hand.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

/// The first start: the field for the invite link or code.
Widget firstStartScreen(OnboardingService service) => mainWindow(
    FirstStartView(service: service, onSetUpByHand: () {}, initialText: ''));

const _progress = OnboardingState(
    phase: OnboardingPhase.joining,
    joinStep: 1,
    server: fernServer,
    company: fernCompany);

/// The end of a join: the computer's name, folder and ID at Fernhill IT.
Widget joiningDoneScreen() => mainWindow(JoiningView(
    state: _progress.copyWith(
        phase: OnboardingPhase.joined,
        deviceName: 'Reception PC',
        folder: 'Front desk',
        deviceId: '418205739'),
    logo: fernLogo(),
    onDone: () {},
    onTryAnother: () {},
    onSetUpByHand: () {}));

void main() {
  testWidgets('Set up by hand leads from the setup screen to the server settings',
      (tester) async {
    useLanguage('en');
    final svc = FakeOnboardingService();
    var settings = 0;
    var finished = 0;
    await pumpScreen(
        tester,
        mainWindow(OnboardingFlow(
            service: svc,
            onFinished: () => finished++,
            onSetUpByHand: () => settings++)),
        size: mainSize);
    await tester.tap(find.text('Set up by hand'));
    expect(settings, 1);
    // The join flow closes, so Back from the settings shows Home once a
    // server is set.
    expect(finished, 1);
    expect(svc.calls, ['dismissFailedJoin']);

    final failed = FakeOnboardingService(const OnboardingState(
        phase: OnboardingPhase.joinFailed, errorKind: OnboardingError.refused));
    failed.dismissFailedJoin();
    expect(failed.current.phase, OnboardingPhase.notSetUp);
    expect(failed.current.errorKind, isNull);
  });

  forBothThemes('first start', (tester, b) async {
    final svc = FakeOnboardingService();
    await pumpScreen(tester, firstStartScreen(svc),
        size: mainSize, brightness: b);
    expect(find.text('Set up NeoDesk'), findsOneWidget);
    await shot(tester, 'client-first-start-default', b);
  });

  forBothThemes('first start with an expired invite', (tester, b) async {
    final svc = FakeOnboardingService(const OnboardingState(
        phase: OnboardingPhase.notSetUp, errorKind: OnboardingError.expired));
    await pumpScreen(
        tester,
        mainWindow(FirstStartView(
            service: svc, onSetUpByHand: () {}, initialText: '7KQ4-M2XD')),
        size: mainSize,
        brightness: b);
    await shot(tester, 'client-first-start-error', b);
  });

  forBothThemes('set up by hand', (tester, b) async {
    final svc = FakeOnboardingService();
    await pumpScreen(
        tester,
        Builder(
          builder: (context) => withDialog(
            context,
            mainWindow(FirstStartView(
                service: svc, onSetUpByHand: () {}, initialText: '')),
            SetupByHandDialog(
              initial: const HandSetup(
                  idServer: fernServer,
                  key: '0eVuKk5nlHiXp+APNn0Y3pC1Iwpwn44JGqrQCsWqmBw='),
              onSave: (_) async => const HandSetupErrors(),
              onCancel: () {},
            ),
          ),
        ),
        size: mainSize,
        brightness: b);
    await shot(tester, 'client-setup-by-hand', b);
  });

  forBothThemes('joining progress', (tester, b) async {
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: _progress,
            logo: fernLogo(),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {})),
        size: mainSize,
        brightness: b,
        accent: fernAccent);
    await shot(tester, 'client-joining-progress', b);
  });

  forBothThemes('joining progress with the icon', (tester, b) async {
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: _progress,
            logo: fernIconMark(34),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {})),
        size: mainSize,
        brightness: b,
        accent: fernAccent);
    await settleFileImages(tester);
    expect(
        tester.getSize(find.descendant(
            of: find.byType(BrandingLogoImage), matching: find.byType(Image))),
        const Size(34, 34));
    await shot(tester, 'client-joining-progress-icon', b);
  });

  forBothThemes('joining done', (tester, b) async {
    await pumpScreen(tester, joiningDoneScreen(),
        size: mainSize, brightness: b, accent: fernAccent);
    expect(find.text('418\u00A0205\u00A0739'), findsOneWidget);
    await shot(tester, 'client-joining-done', b);
  });

  const keyRefusal =
      "This computer's ID is already enrolled with another key. Ask your "
      'administrator to approve the new key or to delete the device in the '
      'console.';
  const refused = OnboardingState(
      phase: OnboardingPhase.joinFailed,
      server: '10.10.10.74',
      errorKind: OnboardingError.refused,
      error: '10.10.10.74 did not accept this computer: $keyRefusal',
      reason: keyRefusal,
      link: 'http://10.10.10.74:5000/join/2EQ9AJ3X');

  forBothThemes('a join refused for its key says what the server said',
      (tester, b) async {
    var triedAgain = 0;
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: refused,
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {},
            onTryAgain: () => triedAgain++)),
        size: mainSize,
        brightness: b);
    expect(find.text('10.10.10.74 answered: $keyRefusal'), findsOneWidget);
    expect(find.textContaining("didn't accept this computer:"), findsNothing);
    expect(find.textContaining('for a new one'), findsNothing);
    expect(find.text("The server didn't accept this computer."),
        findsOneWidget);
    expect(find.textContaining('try the same invite again'), findsOneWidget);
    await tester.tap(find.text('Try again'));
    expect(triedAgain, 1);
    await shot(tester, 'client-joining-refused', b);
  });

  testWidgets('a join without the service blames neither server nor invite',
      (tester) async {
    var triedAgain = 0;
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: parseOnboardingState('{"phase":"joinFailed",'
                '"server":"10.10.10.74","error":"no_service",'
                '"errorText":"The NeoDesk service isn\'t running."}'),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {},
            onTryAgain: () => triedAgain++)),
        size: mainSize);
    expect(find.text("The NeoDesk service isn't running."), findsOneWidget);
    expect(find.textContaining('10.10.10.74 answered'), findsNothing);
    expect(find.textContaining("didn't accept"), findsNothing);
    expect(find.textContaining('for a new one'), findsNothing);
    await tester.tap(find.text('Try again'));
    expect(triedAgain, 1);
  });

  testWidgets('an invite the server did not take still asks for a new one',
      (tester) async {
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: const OnboardingState(
                phase: OnboardingPhase.joinFailed,
                server: fernServer,
                errorKind: OnboardingError.usedUp),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {},
            onTryAgain: () {})),
        size: mainSize);
    expect(find.textContaining('for a new one'), findsOneWidget);
    expect(find.text('Try again'), findsNothing);
  });

  // A server that didn't answer, after a network hiccup or a mistyped
  // address, leaves the invite as it was: the screen offers the same
  // invite again and doesn't send the person for a new one.
  testWidgets('a server that did not answer offers the same invite again',
      (tester) async {
    var triedAgain = 0;
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: const OnboardingState(
                phase: OnboardingPhase.joinFailed,
                server: fernServer,
                errorKind: OnboardingError.unreachable,
                link: 'https://$fernServer/join/2EQ9AJ3X'),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {},
            onTryAgain: () => triedAgain++)),
        size: mainSize);
    expect(find.textContaining('for a new one'), findsNothing);
    expect(find.textContaining('The invite still works'), findsOneWidget);
    await tester.tap(find.text('Try again'));
    expect(triedAgain, 1);
    expect(find.text('Try another code'), findsOneWidget);
  });

  // The notice of a server that didn't answer already says to check the
  // connection and try again; the line under it doesn't say it a second
  // time, on the first start, in Settings and in the Companion alike.
  for (final (lang, connection) in [
    ('en', 'internet connection'),
    ('de', 'Internetverbindung'),
  ]) {
    testWidgets('a server that did not answer says once to check the '
        'connection ($lang)', (tester) async {
      const state = OnboardingState(
          phase: OnboardingPhase.joinFailed,
          server: fernServer,
          errorKind: OnboardingError.unreachable,
          link: 'https://$fernServer/join/2EQ9AJ3X');
      await pumpScreen(
          tester,
          mainWindow(JoiningView(
              state: state,
              onDone: () {},
              onTryAnother: () {},
              onSetUpByHand: () {},
              onTryAgain: () {})),
          size: mainSize,
          lang: lang);
      expect(joinFailedNotice(state), contains(connection));
      expect(joinFailedNext(state), isNot(contains(connection)));
      expect(find.textContaining(connection), findsOneWidget);
    });
  }

  forBothThemes('joining failed', (tester, b) async {
    await pumpScreen(
        tester,
        mainWindow(JoiningView(
            state: const OnboardingState(
                phase: OnboardingPhase.joinFailed,
                server: fernServer,
                errorKind: OnboardingError.usedUp),
            onDone: () {},
            onTryAnother: () {},
            onSetUpByHand: () {})),
        size: mainSize,
        brightness: b);
    await shot(tester, 'client-joining-failed', b);
  });
}

// The Companion's line under Get help about what the computer tells its
// server: idle time and the programs in use, each only while it is on.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/companion/get_help_view.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

String? _line(WidgetTester tester) {
  final found = find.byKey(const ValueKey('rcv-help-shared'));
  return found.evaluate().isEmpty ? null : tester.widget<Text>(found).data;
}

void main() {
  testWidgets('the line follows the policy while the window is open',
      (tester) async {
    SharedUse use = (idle: false, apps: false);
    await pumpScreen(
        tester,
        GetHelpView(
            service: FakeOnboardingService(
                const OnboardingState(phase: OnboardingPhase.joined)),
            onMessages: () {},
            company: 'Fernhill Dental',
            sharedUse: () => use),
        size: const Size(720, 560));
    const idle =
        'This computer tells your support team how long nobody has used it.';
    const apps =
        'This computer tells your support team which programs are in use.';
    expect(_line(tester), isNull);
    for (final (next, text) in [
      ((idle: true, apps: false), idle),
      ((idle: true, apps: true), '$idle $apps'),
      ((idle: false, apps: true), apps),
      ((idle: false, apps: false), null),
    ]) {
      use = next;
      await tester.pump(const Duration(seconds: 6));
      expect(_line(tester), text);
    }
  });

  forBothThemes('companion says it shares idle time', (tester, b) async {
    await pumpScreen(
        tester,
        GetHelpView(
            service: FakeOnboardingService(
                const OnboardingState(phase: OnboardingPhase.joined)),
            onMessages: () {},
            company: 'Fernhill Dental',
            sharedUse: () => (idle: true, apps: false)),
        size: const Size(460, 420),
        brightness: b);
    expect(tester.takeException(), isNull);
    await shot(tester, 'companion-shared-use', b);
  });
}

// The Server page of the settings says "Your invite set this up." only for
// a computer that joined with an invite; without one it said so over "No
// server is set up."

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show globalKey;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/desktop_setting_page.dart'
    show ServerGroupPage;
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'fixtures.dart';
import 'harness.dart';

/// Joins as the client core does: the console option is set once the
/// join worked, and the result comes after redeemJoin returned.
class _JoiningService extends FakeOnboardingService {
  _JoiningService(this.onJoined)
      : super(const OnboardingState(phase: OnboardingPhase.notSetUp));
  final VoidCallback onJoined;

  @override
  Future<void> redeemJoin(String linkOrCode) async {
    emit(current.copyWith(phase: OnboardingPhase.joining, link: linkOrCode));
    Future.delayed(const Duration(milliseconds: 100), () {
      onJoined();
      emit(current.copyWith(phase: OnboardingPhase.joined, server: joinServer));
    });
  }
}

void main() {
  test('without a join the page only says what it is for', () {
    useLanguage('en');
    expect(serverPageLead(''), 'Where this computer connects to.');
    expect(serverPageLead('  '), 'Where this computer connects to.');
    useLanguage('de');
    expect(serverPageLead(''), 'Wohin sich dieser Computer verbindet.');
  });

  test('after a join it names the invite', () {
    useLanguage('en');
    expect(serverPageLead('https://help.fernhill.example'),
        'Where this computer connects to. Your invite set this up.');
    useLanguage('de');
    expect(serverPageLead('https://help.fernhill.example'),
        'Wohin sich dieser Computer verbindet. Deine Einladung hat das eingerichtet.');
  });

  test('languages without a space between sentences get none', () {
    useLanguage('ja');
    expect(serverPageLead('https://help.fernhill.example'),
        '${tr('nd-set-server-lead')}${tr('nd-set-server-lead-invite')}');
    expect(serverPageLead('https://help.fernhill.example'), isNot(contains(' ')));
  });

  // After Join a server on the Server page the lead said nothing of the
  // invite until Settings was built again.
  testWidgets('Join a server on the page names the invite at once',
      (tester) async {
    useLanguage('en');
    await loadNdFonts();
    tester.view.physicalSize = mainSize;
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    var console = '';
    final svc = _JoiningService(() => console = 'https://$joinServer');
    await tester.pumpWidget(GetMaterialApp(
      navigatorKey: globalKey,
      theme: NdTheme.theme(Brightness.light, desktop: true),
      home: Scaffold(
        body: ServerGroupPage(
          readConsole: () => console,
          child: NdButton(
              label: 'Join a server',
              onPressed: () => showJoinServerDialog(svc, currentServer: '')),
        ),
      ),
    ));
    expect(find.text('Where this computer connects to.'), findsOneWidget);

    await tester.tap(find.text('Join a server'));
    await tester.pumpAndSettle();
    await tester.enterText(
        find.descendant(
            of: find.byType(NdDialog), matching: find.byType(EditableText)),
        'https://$joinServer/join/K7Q4-M2XD');
    await tester.pump();
    await tester.tap(find.text('Continue'));
    await tester.pump(const Duration(milliseconds: 200));
    await tester.pumpAndSettle();
    expect(find.byType(NdDialog), findsNothing);
    expect(
        find.text('Where this computer connects to. Your invite set this up.'),
        findsOneWidget);
  });
}

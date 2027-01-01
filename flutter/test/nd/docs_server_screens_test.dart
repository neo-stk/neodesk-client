// The docs show Fernhill IT's console at desk.fernhill-it.de, and that
// domain serves a joke site. Every place that takes a server address says
// so under the field and makes no request.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/nd/nd_dialog_host.dart';
import 'package:flutter_hbb/onboarding/first_start_view.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/setup_by_hand.dart';
import 'package:flutter_hbb/companion/get_help_view.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

const _en = "That's the server from our docs. Yours has a different address.";
const _de =
    'Das ist der Server aus unserer Doku. Deiner hat eine andere Adresse.';

Future<void> _app(WidgetTester tester, Widget page,
    {String lang = 'en'}) async {
  await pumpApp(tester, page, lang: lang);
  await tester.pumpAndSettle();
}

Finder _fieldsIn(Finder parent) =>
    find.descendant(of: parent, matching: find.byType(EditableText));

/// The error under the field labelled [label].
Finder _errorUnder(String label, String text) => find.descendant(
    of: find.ancestor(of: find.text(label), matching: find.byType(NdField)),
    matching: find.text(text));

Future<FakeOnboardingService> _openJoin(WidgetTester tester) async {
  final svc = FakeOnboardingService(
      const OnboardingState(phase: OnboardingPhase.joined));
  await _app(
      tester,
      Center(
          child: NdButton(
              label: 'Open',
              onPressed: () => showJoinServerDialog(svc, currentServer: ''))));
  await tester.tap(find.text('Open'));
  await tester.pumpAndSettle();
  return svc;
}

void main() {
  testWidgets('Join a server: a code with the docs server names it, no join',
      (tester) async {
    final svc = await _openJoin(tester);
    final dialog = find.byType(NdDialog);
    await tester.enterText(_fieldsIn(dialog).first, 'K7Q4-M2XD');
    await tester.pump();
    await tester.enterText(
        _fieldsIn(dialog).at(1), ' HTTPS://Desk.Fernhill-IT.de:3375/ ');
    await tester.pump();
    await tester.tap(find.text('Continue'));
    await tester.pumpAndSettle();
    expect(_errorUnder('Server address', _en), findsOneWidget);
    expect(svc.calls, isEmpty);
    expect(dialog, findsOneWidget);
  });

  testWidgets('Join a server: an invite link to the docs server names it',
      (tester) async {
    final svc = await _openJoin(tester);
    final dialog = find.byType(NdDialog);
    await tester.enterText(
        _fieldsIn(dialog).first, 'https://desk.fernhill-it.de/join/K7Q4-M2XD');
    await tester.pump();
    await tester.tap(find.text('Continue'));
    await tester.pumpAndSettle();
    expect(_errorUnder('Invite link or code', _en), findsOneWidget);
    expect(svc.calls, isEmpty);
  });

  testWidgets('Join a server: a look-alike host still joins', (tester) async {
    final svc = await _openJoin(tester);
    final dialog = find.byType(NdDialog);
    await tester.enterText(_fieldsIn(dialog).first,
        'https://desk.fernhill-it.de.example.com/join/K7Q4-M2XD');
    await tester.pump();
    await tester.tap(find.text('Continue'));
    await tester.pump();
    expect(find.text(_en), findsNothing);
    expect(svc.calls,
        ['redeemJoin:https://desk.fernhill-it.de.example.com/join/K7Q4-M2XD']);
    await tester.pump(const Duration(seconds: 3));
    await tester.pumpAndSettle();
  });

  testWidgets('first start: the docs server next to a code is named under it',
      (tester) async {
    final svc = FakeOnboardingService();
    await _app(tester, FirstStartView(service: svc, onSetUpByHand: () {}));
    final view = find.byType(FirstStartView);
    await tester.enterText(_fieldsIn(view).first, 'K7Q4-M2XD');
    await tester.pump();
    await tester.enterText(_fieldsIn(view).at(1), 'desk.fernhill-it.de.');
    await tester.pump();
    await tester.tap(find.text('Continue'));
    await tester.pumpAndSettle();
    expect(_errorUnder('Server address', _en), findsOneWidget);
    expect(svc.calls, isEmpty);
    // Typing again clears it.
    await tester.enterText(_fieldsIn(view).at(1), 'desk.example.com');
    await tester.pump();
    expect(find.text(_en), findsNothing);
  });

  testWidgets('first start: a neodesk:// link to the docs server, in German',
      (tester) async {
    final svc = FakeOnboardingService();
    await _app(tester, FirstStartView(service: svc, onSetUpByHand: () {}),
        lang: 'de');
    final view = find.byType(FirstStartView);
    await tester.enterText(
        _fieldsIn(view).first, 'neodesk://join/desk.fernhill-it.de/K7Q4-M2XD');
    await tester.pump();
    await tester.tap(find.text('Weiter'));
    await tester.pumpAndSettle();
    expect(find.text(_de), findsOneWidget);
    expect(svc.calls, isEmpty);
  });

  testWidgets('Set up by hand: the docs server is named under its field',
      (tester) async {
    final saved = <HandSetup>[];
    await _app(
        tester,
        Center(
            child: NdButton(
                label: 'Open',
                onPressed: () =>
                    showNdDialog<void>((close, _) => SetupByHandDialog(
                          initial: const HandSetup(idServer: '', key: ''),
                          onCancel: close,
                          onSave: (h) async {
                            saved.add(h);
                            close();
                            return const HandSetupErrors();
                          },
                        )))));
    await tester.tap(find.text('Open'));
    await tester.pumpAndSettle();
    final dialog = find.byType(NdDialog);
    await tester.enterText(_fieldsIn(dialog).first, 'desk.fernhill-it.de');
    await tester.enterText(_fieldsIn(dialog).at(1), 'abc=');
    await tester.pump();
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(find.text(_en), findsOneWidget);
    expect(saved, isEmpty);
    // A relay on the docs domain opens the more section to show it.
    await tester.enterText(_fieldsIn(dialog).first, '10.10.10.74');
    await tester.tap(find.text('Relay and API server'));
    await tester.pumpAndSettle();
    await tester.enterText(
        _fieldsIn(dialog).at(2), 'relay.fernhill-it.de:21117');
    await tester.pump();
    await tester.tap(find.text('Save'));
    await tester.pumpAndSettle();
    expect(find.text(_en), findsOneWidget);
    expect(saved, isEmpty);
  });

  testWidgets('Get help: a support link to the docs server starts nothing',
      (tester) async {
    final svc = FakeOnboardingService(
        const OnboardingState(phase: OnboardingPhase.joined));
    await pumpScreen(tester,
        GetHelpView(service: svc, onMessages: () {}, company: 'Fernhill IT'),
        size: const Size(720, 560));
    await tester.enterText(find.byKey(const ValueKey('rcv-help-code')),
        'https://desk.fernhill-it.de/s/K7Q4-M2XD');
    await tester.pump();
    await tester.tap(find.byKey(const ValueKey('rcv-help-start')));
    await tester.pump();
    expect(find.text(_en), findsOneWidget);
    expect(svc.calls, isEmpty);
  });

  testWidgets('a join link opened from outside says so instead of joining',
      (tester) async {
    await _app(tester, const SizedBox());
    // The link brings the window to the front first.
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        const MethodChannel('window_manager'), (_) async => null);
    addTearDown(() => tester.binding.defaultBinaryMessenger
        .setMockMethodCallHandler(const MethodChannel('window_manager'), null));
    final handled = <String>[];
    final done = confirmOnboardingLink(
        'neodesk://join/desk.fernhill-it.de/K7Q4-M2XD', handled.add);
    await tester.pumpAndSettle();
    expect(find.text(_en), findsOneWidget);
    await tester.tap(find.text('OK'));
    await tester.pumpAndSettle();
    await done;
    expect(handled, isEmpty);
  });
}

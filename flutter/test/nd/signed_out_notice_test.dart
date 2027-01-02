// When the server ended the app's sign-in (a 401 for the account's token),
// the app signed out without a word; the person found out only when the
// address book stopped working (neo-stk/neodesk#428). Now Home shows a
// notice with Sign in. An outgoing-only app has no left column, so there
// the notice sits above the computer lists (neo-stk/neodesk#457).

import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart'
    show ConnectHeader, ConnectSignedOutNotice, SignedOutNotice;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/models/server_sign_out.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  setUpAll(loadNdFonts);

  group('ServerSignOut', () {
    late String token;
    late int signOuts;
    late ServerSignOut s;

    setUp(() {
      token = 'abc';
      signOuts = 0;
      s = ServerSignOut(
        token: () => token,
        signOut: () async {
          signOuts++;
          token = '';
        },
      );
    });

    test('a refused token signs out and says so', () async {
      await s.refused();
      expect(signOuts, 1);
      expect(s.ended.value, isTrue);
      // The address book and the groups refuse the same token as well.
      await s.refused();
      expect(s.ended.value, isTrue);
      s.clear();
      expect(s.ended.value, isFalse);
    });

    test('a refusal without a sign-in says nothing', () async {
      token = '';
      await s.refused();
      expect(signOuts, 1);
      expect(s.ended.value, isFalse);
    });
  });

  test('every 401 sign-out of the models goes through ServerSignOut', () {
    for (final f in [
      'lib/models/user_model.dart',
      'lib/models/ab_model.dart',
      'lib/models/group_model.dart',
    ]) {
      final code = File(f).readAsStringSync();
      expect(code, isNot(contains('userModel.reset(resetOther: true)')),
          reason: f);
      expect(code, contains('serverSignOut.refused()'), reason: f);
    }
  });

  testWidgets('an outgoing-only app shows the notice above its lists',
      (tester) async {
    final s = ServerSignOut(token: () => 'abc', signOut: () async {});
    var signIns = 0;
    await pumpScreen(
      tester,
      size: const Size(420, 200),
      lang: 'en',
      Column(children: [
        ConnectSignedOutNotice(
            show: true, signOut: s, onSignIn: () => signIns++),
        ConnectSignedOutNotice(
            show: false, signOut: s, onSignIn: () => signIns++),
      ]),
    );
    const text = 'The server signed you out of your account.';
    expect(find.text(text), findsNothing);
    await s.refused();
    await tester.pump();
    // Only the one shown for an outgoing-only app.
    expect(find.text(text), findsOneWidget);
    await tester.tap(find.text('Sign in'));
    expect(signIns, 1);
    await tester.tap(find.byTooltip('Close'));
    await tester.pump();
    expect(find.text(text), findsNothing);
  });

  for (final b in Brightness.values) {
    testWidgets('the connect column of an outgoing-only app ($b)',
        (tester) async {
      final s = ServerSignOut(token: () => 'abc', signOut: () async {});
      await s.refused();
      await pumpScreen(
        tester,
        size: const Size(640, 300),
        brightness: b,
        Builder(
          builder: (context) => Container(
            color: context.nd.bg,
            padding: const EdgeInsets.all(24),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                ConnectHeader(
                  field: const NdField(large: true, mono: true),
                  onConnect: () {},
                  moreWays: const [],
                ),
                ConnectSignedOutNotice(
                    show: true, signOut: s, onSignIn: () {}),
              ],
            ),
          ),
        ),
      );
      expect(find.text('The server signed you out of your account.'),
          findsOneWidget);
      await shot(tester, 'signed-out-outgoing-only', b);
    });
  }

  test('the connect column shows the notice for an outgoing-only app', () {
    final page =
        File('lib/desktop/pages/connection_page.dart').readAsStringSync();
    expect(page, contains('ConnectSignedOutNotice('));
    expect(page, contains('show: bind.isOutgoingOnly()'));
    expect(page, contains('signOut: gFFI.userModel.serverSignOut'));
  });

  for (final (lang, text, signIn) in [
    ('en', 'The server signed you out of your account.', 'Sign in'),
    ('de', 'Der Server hat dich von deinem Konto abgemeldet.', 'Anmelden'),
  ]) {
    for (final b in Brightness.values) {
      testWidgets('Home says the server signed you out ($lang, $b)',
          (tester) async {
        var signIns = 0;
        var closes = 0;
        await pumpScreen(
          tester,
          size: const Size(420, 160),
          brightness: b,
          lang: lang,
          Padding(
            padding: const EdgeInsets.all(16),
            child: SignedOutNotice(
                onSignIn: () => signIns++, onClose: () => closes++),
          ),
        );
        expect(find.text(text), findsOneWidget);
        await shot(tester, 'signed-out-notice-$lang', b);
        await tester.tap(find.text(signIn));
        expect(signIns, 1);
        await tester.tap(find.byTooltip(lang == 'en' ? 'Close' : 'Schließen'));
        expect(closes, 1);
      });
    }
  }
}

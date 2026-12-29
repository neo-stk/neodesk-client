// The setup file of another server was opened over the installed Companion:
// the window asks once whether the computer moves, with both servers, for the
// invite the service remembers from that file. Any other join link, as from a
// page or a mail, only brings the window to the front. No leaves everything
// as it was.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show globalKey, handleUriLink, urlLinkToCmdArgs;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/companion/companion_links.dart';
import 'package:flutter_hbb/companion/companion_move.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'harness.dart';

const _invite = 'neodesk://join/desk.fernhill.example/K7Q4M2XD';
const _onServer = JoinLinkFacts(
    installed: true, currentServer: '10.0.0.5:21116', byAdministrator: true);
const _question = 'This computer is on the server 10.0.0.5:21116.';

/// What the service remembers, and what the window did.
class _Service {
  String offered = _invite;
  final did = <String>[];

  late final move = CompanionMove(
    offered: (link) async => link == offered ? offered : '',
    end: (invite) => did.add('end $invite'),
    join: (invite) => did.add('join $invite'),
    toFront: () => did.add('front'),
    facts: () async => _onServer,
  );
}

Future<void> _window(WidgetTester tester, {Size? size, String lang = 'en'}) async {
  useLanguage(lang);
  await loadNdFonts();
  tester.view.physicalSize = size ?? const Size(440, 640);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(GetMaterialApp(
    navigatorKey: globalKey,
    theme: NdTheme.theme(Brightness.light, desktop: true),
    home: const Scaffold(body: SizedBox()),
  ));
  await tester.pumpAndSettle();
  const channel = MethodChannel('window_manager');
  tester.binding.defaultBinaryMessenger
      .setMockMethodCallHandler(channel, (_) async => null);
  addTearDown(() => tester.binding.defaultBinaryMessenger
      .setMockMethodCallHandler(channel, null));
}

Future<void> _tap(WidgetTester tester, String button) async {
  await tester.tap(find.widgetWithText(NdButton, button));
  await tester.pumpAndSettle();
}

void main() {
  testWidgets('the invite of a setup file asks, and yes joins without Unlock',
      (tester) async {
    await _window(tester);
    final s = _Service();
    unawaited(s.move.open(_invite));
    await tester.pumpAndSettle();
    expect(find.text('Join desk.fernhill.example?'), findsOneWidget);
    expect(find.text(_question), findsOneWidget);
    expect(s.did, isEmpty);
    // The core asks for the administrator then, also with an unlock PIN
    await _tap(tester, 'Join');
    expect(s.did, ['join $_invite']);
  });

  testWidgets('no leaves the server and ends the offer', (tester) async {
    await _window(tester);
    final s = _Service();
    unawaited(s.move.open(_invite));
    await tester.pumpAndSettle();
    await _tap(tester, 'Cancel');
    expect(s.did, ['end $_invite']);
  });

  for (final (what, offered, link) in [
    ('no setup file', '', _invite),
    ('another server', _invite, 'neodesk://join/other.example/K7Q4M2XD'),
    ('another invite', _invite, 'neodesk://join/desk.fernhill.example/ABCDEF23'),
  ]) {
    testWidgets('a link asks nothing: $what', (tester) async {
      await _window(tester);
      final s = _Service()..offered = offered;
      unawaited(s.move.open(link));
      await tester.pumpAndSettle();
      expect(find.byType(NdDialog), findsNothing);
      expect(s.did, ['front']);
    });
  }

  testWidgets('one question at a time, and the last setup file counts',
      (tester) async {
    await _window(tester);
    final s = _Service();
    unawaited(s.move.open(_invite));
    await tester.pumpAndSettle();
    const second = 'neodesk://join/second.example/K7Q4M2XD';
    for (final link in ['neodesk://join/x.example/K7Q4M2XD', second]) {
      s.offered = link;
      unawaited(s.move.open(link));
      await tester.pumpAndSettle();
      expect(find.byType(NdDialog), findsOneWidget);
    }
    expect(find.text('Join desk.fernhill.example?'), findsOneWidget);
    await _tap(tester, 'Join');
    expect(s.did, isEmpty, reason: 'the first invite is no longer offered');
    expect(find.text('Join second.example?'), findsOneWidget);
    await _tap(tester, 'Join');
    expect(s.did, ['join $second']);
    expect(find.byType(NdDialog), findsNothing);
  });

  testWidgets('the same link asks once while its question is open',
      (tester) async {
    await _window(tester);
    final s = _Service();
    for (final (button, did) in [('Join', 'join'), ('Cancel', 'end')]) {
      s.did.clear();
      unawaited(s.move.open(_invite));
      unawaited(s.move.open(_invite));
      await tester.pumpAndSettle();
      unawaited(s.move.open(_invite));
      await tester.pumpAndSettle();
      // Opened again later, in the second round, it asks again
      expect(find.byType(NdDialog), findsOneWidget);
      await _tap(tester, button);
      expect(find.byType(NdDialog), findsNothing);
      expect(s.did, ['$did $_invite']);
    }
  });

  testWidgets('the link that starts the window counts as opened',
      (tester) async {
    final opened = <String>[];
    ndCompanionMode = true;
    ndCompanionJoin = opened.add;
    ndCompanionOpen = opened.add;
    addTearDown(() {
      ndCompanionMode = false;
      ndCompanionJoin = null;
      ndCompanionOpen = null;
    });
    // main.dart passes the start arguments on only after a false
    expect(handleUriLink(uriString: _invite), isTrue);
    expect(handleUriLink(uriString: 'neodesk://tickets/24'), isTrue);
    expect(opened, [_invite, 'tickets/24']);
  });

  testWidgets('a link reaches the window as a link', (tester) async {
    final joins = <String>[], pages = <String>[];
    ndCompanionMode = true;
    ndCompanionJoin = joins.add;
    ndCompanionOpen = pages.add;
    addTearDown(() {
      ndCompanionMode = false;
      ndCompanionJoin = null;
      ndCompanionOpen = null;
    });
    expect(urlLinkToCmdArgs(Uri.parse(_invite)), isNull);
    expect(urlLinkToCmdArgs(Uri.parse('neodesk://tickets/24')), isNull);
    expect(joins, [_invite]);
    expect(pages, ['tickets/24']);
  });

  testWidgets('the question fits the smallest window', (tester) async {
    final long = '${'a' * 63}.' * 3 + 'b' * 57;
    for (final (lang, host) in [
      for (final lang in ['en', 'de', 'fr', 'hu', 'ta', 'ja', 'ar'])
        (lang, 'desk.fernhill.example'),
      ('en', long),
    ]) {
      await _window(tester, size: const Size(380, 520), lang: lang);
      final s = _Service()..offered = 'neodesk://join/$host/K7Q4M2XD';
      unawaited(s.move.open(s.offered));
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull, reason: '$lang $host');
      expect(find.byType(NdDialog), findsOneWidget);
      await tester.tap(find.byType(NdButton).first);
      await tester.pumpAndSettle();
      expect(s.did, ['end ${s.offered}'], reason: lang);
    }
  });
}

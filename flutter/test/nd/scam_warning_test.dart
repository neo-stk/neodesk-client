// The scam warning of the desktop app (src/onboard/scam_guard.rs): when the
// connection window and the permanent password warn, what the window shows,
// and that the warning keeps the click count of Allow. With ND_SHOTS_DIR set
// the tests write the pull request's screenshots.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/common/widgets/scam_warning.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_hbb/desktop/pages/server_page.dart' show cmBarAllowed;
import 'package:flutter_hbb/models/server_model.dart' show Client, ClientType;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

const _cmSize = Size(380, 600);
const _dialogSize = Size(640, 420);

/// A request from a desktop app nobody vouched for, as the window shows it.
Widget _request(
    {required bool scamWarning,
    VoidCallback? onAllow,
    ClientType sessionType = ClientType.remote}) {
  final caller = cmCaller(
      name: 'Alex Miller',
      peerId: '828416401',
      vouched: false,
      quickSupport: false,
      offersAllow: true);
  return NdWindowFrame(
    titleBar: NdTitleBar(
      brand: const NdTitleBrand(title: 'NeoDesk'),
      controls: NdWindowControls(onMinimize: () {}),
    ),
    child: CmScreen(
      body: SingleChildScrollView(
        padding: const EdgeInsets.fromLTRB(20, 20, 20, 12),
        child: CmRequestBody(
          header: CmHeader(
              name: caller.name, subtitle: caller.line, mono: caller.lineIsId),
          warning: caller.warning,
          scamWarning: scamWarning,
          sessionType: sessionType,
          name: caller.name,
          permissions: [
            CmPermission(
                label: tr('nd-cm-perm-input'), value: true, onChanged: (_) {}),
            CmPermission(
                label: tr('nd-cm-perm-clipboard'),
                value: true,
                onChanged: (_) {}),
            CmPermission(
                label: tr('nd-cm-perm-files'), value: true, onChanged: (_) {}),
          ],
        ),
      ),
      foot: CmRequestActions(
        onDecline: () {},
        onAllow: onAllow ?? () {},
        allowLabel: scamWarning ? tr('nd-scam-allow') : null,
      ),
      onReportAbuse: () {},
    ),
  );
}

Client _session({bool authorized = true, bool scamWarning = false}) {
  final c = Client(1, authorized, false, false, 'Alex Miller', '828416401',
      true, true, true);
  c.scamWarning = scamWarning;
  return c;
}

void main() {
  group('the connection window warns', () {
    test('before the first request nobody vouches for, and not again', () {
      expect(
          cmScamWarningDue(
              eligible: true, seen: false, authorized: false, offersAllow: true),
          isTrue);
      expect(
          cmScamWarningDue(
              eligible: true, seen: true, authorized: false, offersAllow: true),
          isFalse,
          reason: 'the second time');
    });

    test('as the first session with the one-time password starts', () {
      expect(
          cmScamWarningDue(
              eligible: true, seen: false, authorized: true, offersAllow: false),
          isTrue);
    });

    test('never where the connection said it may not', () {
      // A vouched caller, quick support, a managed device and the permanent
      // password arrive here as not eligible (scam_guard.rs)
      expect(
          cmScamWarningDue(
              eligible: false, seen: false, authorized: false, offersAllow: true),
          isFalse);
      expect(
          cmScamWarningDue(
              eligible: false, seen: false, authorized: true, offersAllow: true),
          isFalse);
    });

    test('not on a request only the password can let in, nor once it ended',
        () {
      expect(
          cmScamWarningDue(
              eligible: true, seen: false, authorized: false, offersAllow: false),
          isFalse);
      expect(
          cmScamWarningDue(
              eligible: true,
              seen: false,
              authorized: true,
              offersAllow: true,
              disconnected: true),
          isFalse);
    });

    test('the card stays open while a session shows the warning', () {
      final warning = _session(scamWarning: true);
      final plain = _session();
      expect(cmBarAllowed([plain]), isTrue);
      expect(cmBarAllowed([warning], warns: (c) => c.scamWarning), isFalse);
      expect(cmBarAllowed([plain], warns: (c) => c.scamWarning), isTrue);
    });
  });

  group('setting a permanent password warns', () {
    test('the first time on a computer no server manages', () {
      expect(
          scamWarningBeforePasswordDue(
              managed: false, quickSupport: false, alreadySet: false, seen: false),
          isTrue);
    });

    test('not again', () {
      expect(
          scamWarningBeforePasswordDue(
              managed: false, quickSupport: false, alreadySet: false, seen: true),
          isFalse);
    });

    test('not on a managed computer, in quick support or when one is set', () {
      expect(
          scamWarningBeforePasswordDue(
              managed: true, quickSupport: false, alreadySet: false, seen: false),
          isFalse);
      expect(
          scamWarningBeforePasswordDue(
              managed: false, quickSupport: true, alreadySet: false, seen: false),
          isFalse);
      expect(
          scamWarningBeforePasswordDue(
              managed: false, quickSupport: false, alreadySet: true, seen: false),
          isFalse);
    });
  });

  forBothThemes('a request with the warning keeps one click to allow',
      (tester, b) async {
    var allowed = 0;
    await pumpScreen(tester, _request(scamWarning: true, onAllow: () => allowed++),
        size: _cmSize, brightness: b);
    expect(find.text(tr('nd-scam-title')), findsOneWidget);
    expect(find.text(tr('nd-scam-text')), findsOneWidget);
    // The warning takes the place of the plain unknown caller notice
    expect(find.text(tr('nd-cm-unknown-warning')), findsNothing);
    expect(find.widgetWithText(NdButton, translate('Decline')), findsOneWidget);
    final allow = find.widgetWithText(NdButton, tr('nd-scam-allow'));
    expect(allow, findsOneWidget);
    expect(find.widgetWithText(NdButton, tr('nd-allow')), findsNothing);
    await shot(tester, 'cm-scam-warning', b);
    await tester.tap(allow);
    await tester.pump();
    expect(allowed, 1, reason: 'one click allows, as before');
  });

  group('the warning says what the session can do', () {
    const variants = {
      ClientType.file: 'nd-scam-text-files',
      ClientType.camera: 'nd-scam-text-camera',
      ClientType.terminal: 'nd-scam-text-terminal',
      ClientType.portForward: 'nd-scam-text-port-forward',
    };

    test('a text for each kind of session', () {
      expect(scamWarningTextKey(ClientType.remote), 'nd-scam-text');
      variants.forEach((type, key) => expect(scamWarningTextKey(type), key));
    });

    test('in every language, and other than the screen control text', () {
      final codes = langCodes();
      expect(codes.length, greaterThanOrEqualTo(50));
      for (final code in codes) {
        final table = langTable(code);
        final screen = table['nd-scam-text'];
        expect(screen, isNotNull, reason: code);
        for (final key in variants.values) {
          final text = table[key];
          expect(text, isNotNull, reason: '$code $key');
          expect(text, isNot(screen), reason: '$code $key');
          expect(variants.values.where((k) => table[k] == text).length, 1,
              reason: '$code $key is the same as another kind');
        }
      }
    });

    forBothThemes('a file transfer warns about the files, not the screen',
        (tester, b) async {
      await pumpScreen(
          tester, _request(scamWarning: true, sessionType: ClientType.file),
          size: _cmSize, brightness: b);
      final files = tr('nd-scam-text-files');
      expect(files, contains('see and change your files'));
      expect(files, isNot(contains('screen')));
      expect(find.text(files), findsOneWidget);
      expect(find.text(tr('nd-scam-text')), findsNothing);
      await shot(tester, 'cm-scam-warning-files', b);
    });

    testWidgets('a desktop session keeps the screen text', (tester) async {
      await pumpScreen(tester, _request(scamWarning: true), size: _cmSize);
      expect(find.text(tr('nd-scam-text')), findsOneWidget);
      expect(tr('nd-scam-text'), contains('see your screen'));
    });
  });

  testWidgets('a request without the warning is as before', (tester) async {
    await pumpScreen(tester, _request(scamWarning: false), size: _cmSize);
    expect(find.text(tr('nd-scam-title')), findsNothing);
    expect(find.text(tr('nd-cm-unknown-warning')), findsOneWidget);
    expect(find.widgetWithText(NdButton, tr('nd-allow')), findsOneWidget);
  });

  forBothThemes('the warning before a permanent password', (tester, b) async {
    bool? answer;
    await pumpScreen(
        tester,
        Center(
          child: NdScamPasswordDialog(
              onCancel: () => answer = false, onUnderstood: () => answer = true),
        ),
        size: _dialogSize,
        brightness: b);
    expect(find.text(tr('nd-scam-title')), findsOneWidget);
    expect(find.text(tr('nd-scam-text')), findsOneWidget);
    await shot(tester, 'password-scam-warning', b);
    await tester.tap(find.widgetWithText(NdButton, translate('Cancel')));
    expect(answer, isFalse);
    await tester.tap(find.widgetWithText(NdButton, tr('nd-scam-understood')));
    expect(answer, isTrue);
  });
}

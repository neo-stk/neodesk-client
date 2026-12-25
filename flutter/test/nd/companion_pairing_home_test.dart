// The Companion's Home says what is true about this computer on its
// server (neodeskapp/neodesk#716). The code to add the computer shows
// while the server doesn't have it: before the server approved it, while
// it waits for approval, after it was deleted in the console or moved to
// another server. Once the server has it, a link shows the code again on
// purpose. The status line names the support team, else the console's
// host, never the relay's. With ND_SHOTS_DIR set it writes the pictures of
// the pull request.

import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_status.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/models/state_model.dart' show SvcStatus;
import 'package:flutter_test/flutter_test.dart';
import 'package:qr_flutter/qr_flutter.dart';

import 'fixtures.dart';
import 'harness.dart';

const _id = '418205739';
const _api = 'https://$fernServer';
const _relay = 'relay.fernhill.example';

String _standing(Map<String, Object> fields) => jsonEncode(fields);

final _added = _standing({'added_id': _id, 'added_server': _api});

/// The Companion's Home as the app builds it for [standing] (the option
/// neodesk-device-standing) and the service's [status].
Widget _home({
  required String standing,
  SvcStatus status = SvcStatus.ready,
  bool shown = false,
  String company = '',
  String idServer = _relay,
  String apiServer = _api,
}) {
  return Builder(builder: (context) {
    final server = homeServerName(
        apiServer: apiServer, idServer: idServer, company: company);
    final card = PairingQrCard(
      code: QrImageView(
          data: jsonEncode({
            'type': 'neodesk-agent-pairing',
            'version': 1,
            'server': apiServer,
            'device_id': _id,
          }),
          size: 170,
          backgroundColor: context.nd.white),
      deviceId: _id,
    );
    return mainWindow(
        HomeLayout(
          left: ThisComputerColumn(
            id: _id,
            password: 'k7m2qx9w',
            status: homeStatusOf(HomeStatusFacts(
                server: server, status: status, standing: standing)),
            onNewPassword: () async {},
            notices: [
              PairingSection(
                added: serverHasComputer(standing,
                    deviceId: _id, apiServer: apiServer),
                shown: shown,
                card: card,
                onShow: () {},
                onHide: () {},
              ),
            ],
          ),
        ),
        branded: company.isNotEmpty);
  });
}

const _size = Size(472, 800);

void main() {
  group('whether the server has this computer', () {
    test('an approval of this ID on this server', () {
      expect(serverHasComputer(_added, deviceId: _id, apiServer: _api), isTrue);
      // The ID as the field shows it, in groups
      expect(
          serverHasComputer(_added,
              deviceId: '418 205 739', apiServer: ' $_api '),
          isTrue);
    });

    test('nothing heard yet, or an older app or server', () {
      expect(serverHasComputer('', deviceId: _id, apiServer: _api), isFalse);
      expect(serverHasComputer('not json', deviceId: _id, apiServer: _api),
          isFalse);
    });

    test('moved to another server or given another ID', () {
      expect(
          serverHasComputer(_added,
              deviceId: _id, apiServer: 'https://desk.other.example'),
          isFalse);
      expect(serverHasComputer(_added, deviceId: '702118446', apiServer: _api),
          isFalse);
      expect(serverHasComputer(_added, deviceId: '', apiServer: _api), isFalse);
    });

    test('anything the server said since takes the approval back', () {
      for (final more in <Map<String, Object>>[
        {'enrollment': 'pending'},
        {'enrollment': 'rejected', 'reason': 'Device has been removed'},
        {'banned': true},
        {'signal': 'pending'},
        {'signal': 'refused'},
      ]) {
        final standing =
            _standing({'added_id': _id, 'added_server': _api, ...more});
        expect(serverHasComputer(standing, deviceId: _id, apiServer: _api),
            isFalse,
            reason: '$more');
      }
    });
  });

  group('the server on the status line', () {
    test('the support team when the branding names it', () {
      expect(
          homeServerName(
              apiServer: _api, idServer: _relay, company: fernCompany),
          fernCompany);
    });

    test('the console, not the relay', () {
      expect(homeServerName(apiServer: _api, idServer: _relay), fernServer);
      expect(
          homeServerName(
              apiServer: 'https://$fernServer:8443/console', idServer: _relay),
          fernServer);
      // NeoDesk's own name is no support team's
      expect(
          homeServerName(apiServer: _api, idServer: _relay, company: 'NeoDesk'),
          fernServer);
    });

    test('the ID server when no API server is set', () {
      expect(homeServerName(apiServer: '', idServer: '$_relay:21116'), _relay);
      expect(homeServerName(apiServer: '', idServer: ''), '');
    });

    test('an IPv6 address stays whole', () {
      for (final id in ['2001:db8::1', '[2001:db8::1]:21116']) {
        expect(homeServerName(apiServer: '', idServer: id), '2001:db8::1');
      }
    });
  });

  for (final (lang, title, show, hide, ready, approval) in [
    (
      'en',
      'Your support team adds this computer in the NeoDesk console with this '
          'code.',
      'Show the code to add this computer',
      'Hide the code',
      'Ready. Connected to $fernCompany',
      'Waiting for an admin to approve this computer.',
    ),
    (
      'de',
      'Mit diesem Code fügt dein Support-Team diesen Computer in der '
          'NeoDesk-Konsole hinzu.',
      'Code zum Hinzufügen dieses Computers zeigen',
      'Code ausblenden',
      'Bereit. Verbunden mit $fernCompany',
      'Wartet darauf, dass ein Admin diesen Computer freigibt.',
    ),
  ]) {
    testWidgets('before the server has the computer, the code shows ($lang)',
        (tester) async {
      await pumpScreen(tester, _home(standing: ''), size: _size, lang: lang);
      expect(find.text(title), findsOneWidget);
      expect(find.text(show), findsNothing);
      expect(find.text('Ready. Connected to $fernServer'),
          lang == 'en' ? findsOneWidget : findsNothing);
      expect(find.textContaining(_relay), findsNothing);
    });

    testWidgets('waiting for approval, the code shows ($lang)', (tester) async {
      await pumpScreen(
          tester,
          _home(
              standing: _standing({'enrollment': 'pending'}),
              status: SvcStatus.notReady),
          size: _size,
          lang: lang);
      expect(find.text(approval), findsOneWidget);
      expect(find.text(title), findsOneWidget);
    });

    testWidgets('once the server has it, only the link to the code ($lang)',
        (tester) async {
      await pumpScreen(tester, _home(standing: _added, company: fernCompany),
          size: _size, lang: lang);
      expect(find.text(title), findsNothing);
      expect(find.byType(QrImageView), findsNothing);
      expect(find.text(show), findsOneWidget);
      expect(find.text(ready), findsOneWidget);
    });

    testWidgets('the link shows the code again on purpose ($lang)',
        (tester) async {
      await pumpScreen(
          tester, _home(standing: _added, company: fernCompany, shown: true),
          size: _size, lang: lang);
      expect(find.text(title), findsOneWidget);
      expect(find.text(hide), findsOneWidget);
      expect(find.text(show), findsNothing);
    });

    testWidgets('deleted in the console or moved, the code is back ($lang)',
        (tester) async {
      // The status check after the heartbeat's "unknown" forgot the approval
      await pumpScreen(tester, _home(standing: ''), size: _size, lang: lang);
      expect(find.text(title), findsOneWidget);
      // Another server than the one that approved it
      await pumpScreen(tester,
          _home(standing: _added, apiServer: 'https://desk.other.example'),
          size: _size, lang: lang);
      expect(find.text(title), findsOneWidget);
      expect(find.text(show), findsNothing);
    });
  }

  testWidgets('the link and the hide link call back', (tester) async {
    var shown = 0, hidden = 0;
    Widget section(bool isShown) => SizedBox(
          width: 392,
          child: PairingSection(
            added: true,
            shown: isShown,
            card: const SizedBox(height: 40),
            onShow: () => shown++,
            onHide: () => hidden++,
          ),
        );
    await pumpScreen(tester, section(false), size: const Size(420, 200));
    await tester.tap(find.text('Show the code to add this computer'));
    expect(shown, 1);
    await pumpScreen(tester, section(true), size: const Size(420, 200));
    await tester.tap(find.text('Hide the code'));
    expect(hidden, 1);
  });

  // The pictures of the pull request
  forBothThemes('companion home, server has the computer', (tester, b) async {
    await pumpScreen(tester, _home(standing: _added, company: fernCompany),
        size: _size, brightness: b, accent: fernAccent);
    await shot(tester, 'companion-home-added', b);
  });

  forBothThemes('companion home, waiting for approval', (tester, b) async {
    await pumpScreen(
        tester,
        _home(
            standing: _standing({'enrollment': 'pending'}),
            status: SvcStatus.notReady,
            company: fernCompany),
        size: _size,
        brightness: b,
        accent: fernAccent);
    await shot(tester, 'companion-home-pending', b);
  });

  forBothThemes('companion home, code shown on purpose', (tester, b) async {
    await pumpScreen(
        tester, _home(standing: _added, company: fernCompany, shown: true),
        size: _size, brightness: b, accent: fernAccent);
    await shot(tester, 'companion-home-shown', b);
  });
}

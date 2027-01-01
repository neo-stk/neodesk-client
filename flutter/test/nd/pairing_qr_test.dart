// The Companion's Home before and after it knows its server. Before, a card
// asks for the server address the support team gave; after, a pairing QR
// code carries the computer's ID. Until the service has reported the ID the
// field shows a placeholder, which is translated, and that placeholder must
// never end up in the code. Both cards speak the app's language.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd_window.dart' show tr;
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

Widget _setup({String message = ''}) => SizedBox(
      width: 392,
      child: SupportSetupCard(
        controller: TextEditingController(),
        busy: false,
        message: message,
        onConnect: () {},
      ),
    );

void main() {
  for (final lang in ['en', 'de']) {
    test('no ID for the QR code while the field shows the placeholder ($lang)',
        () {
      useLanguage(lang);
      final placeholder = tr('Generating ...');
      expect(pairingDeviceId(placeholder, placeholder), '');
      expect(pairingDeviceId(' $placeholder ', placeholder), '');
    });
  }

  test('the ID goes into the QR code once it is there', () {
    expect(pairingDeviceId(' 418205739 ', 'Generating…'), '418205739');
    expect(pairingDeviceId('', 'Generating…'), '');
  });

  test('the setup card takes an http or https address and keeps its origin',
      () {
    expect(supportServerOrigin(' https://support.example.com/console/ '),
        'https://support.example.com');
    expect(supportServerOrigin('HTTP://10.0.0.5:21114'), 'http://10.0.0.5:21114');
    expect(supportServerOrigin('support.example.com'), isNull);
    expect(supportServerOrigin('ftp://support.example.com'), isNull);
    expect(supportServerOrigin('https://'), isNull);
    expect(supportServerOrigin(''), isNull);
  });

  test('Connect takes the ID server from the host, without the console port',
      () {
    // The address a person types is the console's: its port (3375, or a
    // proxy's) is not the ID server's.
    expect(supportIdServer('https://support.example.com'),
        'support.example.com');
    expect(supportIdServer('http://192.168.1.10:3375'), '192.168.1.10');
    expect(supportIdServer('https://support.example.com:8443'),
        'support.example.com');
    expect(supportIdServer('http://[fd00::5]:3375'), '[fd00::5]');
  });

  testWidgets('the setup card asks for the support team\'s server (en)',
      (tester) async {
    useLanguage('en');
    await pumpScreen(
        tester, _setup(message: tr('nd-home-support-setup-error-address')),
        size: const Size(420, 360));
    expect(find.text('Connect to your support team'), findsOneWidget);
    expect(
        find.text('Enter the server address your support team gave you. '
            'NeoDesk sets up the rest.'),
        findsOneWidget);
    expect(find.text('Server address'), findsOneWidget);
    expect(find.text('Connect'), findsOneWidget);
    expect(
        find.text("That isn't a server address. Enter it as your support team "
            'gave it to you, starting with https://.'),
        findsOneWidget);
    expect(find.textContaining('NeoDesk Support'), findsNothing);
    expect(find.textContaining('panel'), findsNothing);
  });

  for (final (lang, title) in [
    ('en', 'Your support team adds this computer in the NeoDesk console with '
        'this code.'),
    ('de', 'Mit diesem Code fügt dein Support-Team diesen Computer in der '
        'NeoDesk-Konsole hinzu.'),
  ]) {
    testWidgets('the pairing code says who uses it ($lang)', (tester) async {
      await pumpScreen(
          tester,
          const SizedBox(
            width: 392,
            child: PairingQrCard(
                code: SizedBox(width: 170, height: 170), deviceId: '418205739'),
          ),
          size: const Size(420, 360),
          lang: lang);
      expect(find.text(title), findsOneWidget);
      expect(find.text('418205739'), findsOneWidget);
      expect(find.textContaining('agent'), findsNothing);
    });
  }
}

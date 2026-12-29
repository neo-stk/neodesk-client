// The window says that the install left the password and other locked settings
// behind, until somebody closes the notice.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/locks_left_notice.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  testWidgets('the notice comes with the option and goes when it is closed',
      (tester) async {
    var option = '';
    var proxy = '';
    final text = find.textContaining("The install didn't take over");
    final twoFactor = find.textContaining('two-factor authentication');
    await pumpScreen(
        tester,
        Material(
          child: LocksLeftNotice(
            read: () => option,
            readProxy: () => proxy,
            onClose: () async => option = proxy = '',
            translate: translate,
            poll: const Duration(seconds: 1),
          ),
        ),
        size: const Size(480, 200));
    expect(text, findsNothing);
    for (final value in ['Y', '2fa']) {
      option = value;
      await tester.pump(const Duration(seconds: 1));
      await tester.pump();
      expect(text, findsOneWidget);
      expect(twoFactor, value == '2fa' ? findsOneWidget : findsNothing);
    }
    proxy = 'left';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(
        find.textContaining(
            "settings. Your proxy wasn't taken over. An administrator can enter it under Settings > Server."),
        findsOneWidget);
    await tester.tap(find.byTooltip('Close'));
    await tester.pump();
    expect(text, findsNothing);
    expect((option, proxy), ('', ''));

    // A proxy that came over, with nothing left behind
    proxy = '192.0.2.7:1080';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text("This computer's connections go through the proxy 192.0.2.7:1080."),
        findsOneWidget);
    await tester.tap(find.byTooltip('Close'));
    await tester.pump();
    expect(find.textContaining('proxy'), findsNothing);
  });

  test('the notice says both when something stayed and the proxy came', () {
    useLanguage('de');
    addTearDown(() => useLanguage('en'));
    expect(
        locksLeftText('Y', 'proxy.example.com:3128', translate),
        '${translate('nd-install-locks-left')} '
        'Die Verbindungen dieses Computers laufen über den Proxy proxy.example.com:3128.');
    expect(locksLeftText('', 'left', translate),
        'Dein Proxy wurde nicht übernommen. Ein Administrator kann ihn unter Einstellungen > Server eintragen.');
    expect(locksLeftText('', '', translate), isNull);
  });

  test('the proxy is named when its value is a host and a port', () {
    final longest = '${'a' * 255}:1080';
    expect(longest.length, 260);
    for (final proxy in [
      'proxy.example.com:3128',
      '192.0.2.7:1',
      '[2001:db8::1]:65535',
      longest,
    ]) {
      expect(locksLeftText('', proxy, translate),
          "This computer's connections go through the proxy $proxy.");
    }
    for (final proxy in [
      'proxy.example.com 1080:1080',
      'Call 555 now:1080',
      'a$longest',
      'proxy.example.com',
      'proxy.example.com:',
      ':1080',
      'proxy.example.com:0',
      'proxy.example.com:65536',
      'proxy.example.com:1080\n',
      'anna:hidden@proxy.example.com:1080',
      'http://proxy.example.com:1080',
    ]) {
      expect(locksLeftText('', proxy, translate), isNull, reason: proxy);
      expect(locksLeftText('Y', proxy, translate),
          translate('nd-install-locks-left'),
          reason: proxy);
    }
  });

  test('the notice names the settings page as the page is called', () {
    addTearDown(() => useLanguage('en'));
    for (final lang in ['en', 'de', 'fr', 'ja', 'ar']) {
      useLanguage(lang);
      expect(locksLeftText('', 'left', translate),
          contains('${translate('Settings')} > ${translate('nd-set-server')}'),
          reason: lang);
    }
  });
}

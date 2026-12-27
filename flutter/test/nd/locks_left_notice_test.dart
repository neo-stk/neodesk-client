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
    expect(find.textContaining('That includes the proxy.'), findsOneWidget);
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
    expect(locksLeftText('', '', translate), isNull);
  });
}

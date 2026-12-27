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
    final text = find.textContaining("The install didn't take over");
    final twoFactor = find.textContaining('two-factor authentication');
    await pumpScreen(
        tester,
        Material(
          child: LocksLeftNotice(
            read: () => option,
            onClose: () async => option = '',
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
    await tester.tap(find.byTooltip('Close'));
    await tester.pump();
    expect(text, findsNothing);
    expect(option, '');
  });
}

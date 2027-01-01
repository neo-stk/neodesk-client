// What a screen reader hears for the close button of a dialog.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

void main() {
  testWidgets('an NdDialog without a close tooltip names its close button in '
      'the app\'s language', (tester) async {
    await pumpScreen(
        tester,
        Center(
          child: NdDialog(
            title: 'Titel',
            onClose: () {},
            children: const [SizedBox(height: 40)],
            actions: const [],
          ),
        ),
        size: mainSize,
        lang: 'de');
    expect(find.byTooltip('Schließen'), findsOneWidget);
    expect(find.byTooltip('Close'), findsNothing);
  });
}

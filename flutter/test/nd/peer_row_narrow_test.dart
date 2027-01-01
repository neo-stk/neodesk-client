// A computer's row keeps its name and ID readable in a narrow list, such
// as the address book with its tag list beside it in a window of 1100
// pixels. The system and status columns had fixed widths and
// left the name no room at all: the row showed "Linux  Online" and no
// name or ID.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

const _name = 'box-node-e5f7abe07612b684';

Widget _row(double width) => Align(
      alignment: Alignment.topLeft,
      child: SizedBox(
        width: width,
        child: NdPeerRow(
          name: _name,
          id: '245884138',
          platform: 'Linux',
          online: true,
          onConnect: () {},
          onMenu: (_) {},
        ),
      ),
    );

double _nameWidth(WidgetTester tester) =>
    tester.getSize(find.text(_name)).width;

void main() {
  testWidgets('the name keeps its room in the address book of a small window',
      (tester) async {
    // The address book's list beside its tag list in a window of 1100.
    await pumpScreen(tester, _row(352), size: const Size(800, 200));
    expect(_nameWidth(tester), greaterThanOrEqualTo(100));
    expect(find.text('245 884 138'), findsOneWidget);
    expect(
        tester.getSize(find.text('245 884 138')).width, greaterThan(60));
    // The system's mark and the status stay, the system's name goes.
    expect(find.text('Linux'), findsNothing);
    expect(find.text(tr('nd-online')), findsOneWidget);
  });

  testWidgets('a very narrow row gives up the status before the name',
      (tester) async {
    await pumpScreen(tester, _row(300), size: const Size(800, 200));
    expect(_nameWidth(tester), greaterThanOrEqualTo(100));
    expect(find.text(tr('nd-online')), findsNothing);
  });

  testWidgets('a wide row keeps every column', (tester) async {
    await pumpScreen(tester, _row(520), size: const Size(800, 200));
    expect(find.text('Linux'), findsOneWidget);
    expect(find.text(tr('nd-online')), findsOneWidget);
  });
}

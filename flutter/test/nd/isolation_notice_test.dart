// While the device's IT isolates the computer, the windows show the note
// "Isolated by your IT" with the sender's name and the end time; it goes
// once the service clears the option (src/response/mod.rs).

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/isolation_notice.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  Widget notice(String Function() read) => Material(
        child: Builder(
          builder: (_) => IsolationNotice(
            read: read,
            translate: translate,
            poll: const Duration(seconds: 1),
          ),
        ),
      );

  testWidgets('the note names the IT and goes when the isolation ends',
      (tester) async {
    var raw = '{"it_name":"Example Ltd","until":""}';
    await pumpScreen(tester, notice(() => raw), size: const Size(480, 200));
    expect(find.textContaining('Isolated by your IT (Example Ltd)'),
        findsOneWidget);
    expect(find.textContaining('ends on'), findsNothing);
    raw = '';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.textContaining('Isolated by your IT'), findsNothing);
  });

  testWidgets('nothing isolated shows nothing', (tester) async {
    await pumpScreen(tester, notice(() => ''), size: const Size(480, 200));
    expect(find.byType(Text), findsNothing);
  });

  testWidgets('the note says when the isolation ends, in local time',
      (tester) async {
    await pumpScreen(tester, notice(() => ''), size: const Size(480, 200));
    final until = DateTime.utc(2026, 12, 7, 14, 0);
    final text = isolationNoteText(
        '{"it_name":"","until":"2026-12-07T14:00:00.000Z"}', translate)!;
    expect(text, startsWith('Isolated by your IT:'));
    expect(
        text,
        endsWith('The isolation ends on '
            '${NdFormat.dateTime(until.toLocal())}.'));
  });

  testWidgets('the German note says du', (tester) async {
    await pumpScreen(tester, notice(() => '{"it_name":"","until":""}'),
        size: const Size(480, 200), lang: 'de');
    expect(find.textContaining('die deine IT erlaubt'), findsOneWidget);
  });
}

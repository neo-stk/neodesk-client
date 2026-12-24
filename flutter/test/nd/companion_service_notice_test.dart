// The installed Companion on macOS offers its background service until it
// is installed: Install starts the install, and the notice goes once the
// service is there (neodeskapp/neodesk#280).

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/companion/companion_service_notice.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  // The texts are looked up as the widget builds, in the harness's language.
  Widget notice(bool Function() installed, VoidCallback install) =>
      Material(
        child: Builder(
          builder: (_) => CompanionServiceNotice(
            text: translate('nd-companion-daemon'),
            action: translate('Install'),
            installed: installed,
            install: install,
            poll: const Duration(seconds: 1),
            pollFor: const Duration(seconds: 10),
          ),
        ),
      );

  testWidgets('a Companion without its service offers to install it',
      (tester) async {
    var installed = false;
    var installs = 0;
    await pumpScreen(tester, notice(() => installed, () => installs++),
        size: const Size(480, 200));
    expect(find.textContaining('updates itself'), findsOneWidget);
    await tester.tap(find.text('Install'));
    await tester.pump();
    expect(installs, 1);
    // The person is still typing the password: the notice stays
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Install'), findsOneWidget);
    installed = true;
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('Install'), findsNothing);
  });

  testWidgets('a Companion with its service shows nothing', (tester) async {
    await pumpScreen(tester, notice(() => true, () {}),
        size: const Size(480, 200));
    expect(find.text('Install'), findsNothing);
  });

  testWidgets('a Companion that joins later offers it then', (tester) async {
    var installed = true;
    await pumpScreen(tester, notice(() => installed, () {}),
        size: const Size(480, 200));
    expect(find.text('Install'), findsNothing);
    installed = false;
    await tester.pump(const Duration(seconds: 6));
    await tester.pump();
    expect(find.text('Install'), findsOneWidget);
  });

  testWidgets('the German notice says du', (tester) async {
    await pumpScreen(tester, notice(() => false, () {}),
        size: const Size(480, 200), lang: 'de');
    expect(find.textContaining('Installiere den Hintergrunddienst'),
        findsOneWidget);
  });
}

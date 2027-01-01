import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

const _rows = [
  ('Accounting laptop', '702118446', 'Windows 11', 'Today, 09:41', true, true),
  ('Workshop PC', '315880902', 'Windows 10', 'Yesterday', true, false),
  ("Mara's MacBook", '884120377', 'macOS 15', '18 Nov', false, true),
  ('Build server', '120455908', 'Ubuntu 24.04', '12 Nov', true, false),
  ('Home office', '557301264', 'Windows 11', '2 Nov', false, false),
];

void _noop() {}

/// The main window's Home with five recent computers (also used by
/// languages_fit_test.dart).
Widget homeScreen({
  bool branded = false,
  Widget? serverLogo,
}) {
  return Builder(builder: (context) {
    final status = HomeStatus(
        NdStatusKind.good, tr('nd-home-status-ready', [fernServer]));
    final left = ThisComputerColumn(
      id: '418205739',
      password: 'k7m2qx9w',
      status: status,
      onNewPassword: () async {},
      support: branded
          ? HomeSupportContact(
              company: fernCompany,
              phone: '+49 30 5550 1420',
              email: 'help@fernhill.example',
              website: 'fernhill.example',
              onEmail: _noop,
              onWebsite: _noop)
          : null,
      poweredBy: branded ? const NdPoweredBy(onOpen: _noop) : null,
    );
    final list = Column(children: [
      for (var i = 0; i < _rows.length; i++)
        NdPeerRow(
          name: _rows[i].$1,
          id: _rows[i].$2,
          platform: _rows[i].$3,
          lastSeen: _rows[i].$4,
          online: _rows[i].$5,
          favourite: _rows[i].$6,
          showStatus: true,
          forceHover: i == 0,
          onConnect: () {},
          onMenu: (_) {},
        ),
    ]);
    final right = Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        ConnectHeader(
          field: const NdField(large: true, mono: true),
          onConnect: () {},
          moreWays: [(tr('nd-home-files-only'), () {})],
        ),
        const SizedBox(height: 22),
        PeerListHeader<int>(
          tabs: [
            NdTab(0, tr('nd-tab-recent')),
            NdTab(1, tr('nd-tab-favourites')),
            NdTab(2, tr('nd-tab-network')),
            NdTab(3, tr('nd-tab-address-book')),
          ],
          value: 0,
          onChanged: (_) {},
          search: NdSearchField(
              placeholder: tr('nd-search'), width: 170, height: 30),
        ),
        list,
      ],
    );
    return mainWindow(HomeLayout(left: left, right: right),
        branded: branded, serverLogo: serverLogo);
  });
}

void main() {
  forBothThemes('home', (tester, b) async {
    await pumpScreen(tester, homeScreen(), size: mainSize, brightness: b);
    expect(find.text('418\u00A0205\u00A0739'), findsOneWidget);
    await shot(tester, 'client-home-default', b);
  });

  forBothThemes('home branded', (tester, b) async {
    await pumpScreen(tester, homeScreen(branded: true),
        size: mainSize, brightness: b, accent: fernAccent);
    await shot(tester, 'client-home-branded', b);
  });

  // The hoster's square icon in the title bar, in place of the logo
  forBothThemes('home branded with the icon', (tester, b) async {
    await pumpScreen(
        tester, homeScreen(branded: true, serverLogo: fernIconMark(18)),
        size: mainSize, brightness: b, accent: fernAccent);
    await settleFileImages(tester);
    expect(
        tester.getSize(find.descendant(
            of: find.byType(BrandingLogoImage), matching: find.byType(Image))),
        const Size(18, 18));
    await shot(tester, 'client-home-branded-icon', b);
  });

  testWidgets('Copy puts the ID without spaces on the clipboard',
      (tester) async {
    String? copied;
    tester.binding.defaultBinaryMessenger
        .setMockMethodCallHandler(SystemChannels.platform, (call) async {
      if (call.method == 'Clipboard.setData') {
        copied = (call.arguments as Map)['text'] as String?;
      }
      return null;
    });
    await pumpScreen(
        tester,
        ThisComputerColumn(
          id: '418205739',
          password: 'k7m2qx9w',
          status: const HomeStatus(NdStatusKind.good, 'Ready'),
        ),
        size: const Size(392, 600));
    await tester.tap(find.text('Copy').first);
    await tester.pump();
    expect(copied, '418205739');
    expect(find.text('Copied'), findsOneWidget);
    await tester.pump(const Duration(milliseconds: 1600));
    expect(find.text('Copied'), findsNothing);
  });

  testWidgets('the password shows only after Show and the row hides for Only Allow',
      (tester) async {
    await pumpScreen(
        tester,
        ThisComputerColumn(
          id: '418205739',
          password: 'k7m2qx9w',
          status: const HomeStatus(NdStatusKind.good, 'Ready'),
        ),
        size: const Size(392, 600));
    expect(find.text('k7m2qx9w'), findsNothing);
    await tester.tap(find.text('Show'));
    await tester.pump();
    expect(find.text('k7m2qx9w'), findsOneWidget);

    await pumpScreen(
        tester,
        ThisComputerColumn(
          id: '418205739',
          password: 'k7m2qx9w',
          onlyClick: true,
          status: const HomeStatus(NdStatusKind.good, 'Ready'),
        ),
        size: const Size(392, 600));
    expect(find.text('Show'), findsNothing);
    expect(find.textContaining('You decide each time'), findsOneWidget);
  });
}

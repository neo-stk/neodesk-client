// Report abuse in the connection window (cm_widgets.dart CmScreen): the
// person whose computer is being controlled can open the website's abuse
// page from the request and from the session card. The window's page
// (server_page.dart) needs the client core, so the tests build the card
// from the parts the page uses, as cm_screens_test.dart does.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

const _cmSize = Size(380, 600);

Widget _frame(Widget child) => NdWindowFrame(
      titleBar: NdTitleBar(
        brand: NdTitleBrand(
            title: cmWindowTitle('NeoDesk', quickSupport: false)),
        controls: NdWindowControls(onMinimize: () {}),
      ),
      child: child,
    );

List<CmPermission> _perms() =>
    cmPerms(['input', 'clipboard', 'files', 'sound'], off: ['files']);

/// The card of a running session, as the page builds it.
Widget _session(VoidCallback onReportAbuse) => _frame(CmScreen(
      onReportAbuse: onReportAbuse,
      body: Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
        Padding(
          padding: const EdgeInsets.fromLTRB(20, 20, 20, 0),
          child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                CmHeader(
                    name: 'Mara Jensen',
                    subtitle: cmConnectedFor(const Duration(minutes: 4))),
                const SizedBox(height: 16),
                CmTabs(value: CmTab.access, onChanged: (_) {}),
              ]),
        ),
        Expanded(
          child: CmTabBody(
            tab: CmTab.access,
            access: _perms(),
            chat: (_) => const SizedBox(),
            files: (_) => const SizedBox(),
          ),
        ),
      ]),
      foot: NdButton(
          label: tr('nd-cm-stop'),
          kind: NdButtonKind.danger,
          size: NdButtonSize.lg,
          block: true,
          onPressed: () {}),
    ));

/// A request from a caller nobody confirmed.
Widget _request(VoidCallback onReportAbuse) {
  final caller = cmCaller(
      name: 'Support Desk',
      peerId: '123456789',
      vouched: false,
      quickSupport: false,
      offersAllow: true);
  return _frame(CmScreen(
    onReportAbuse: onReportAbuse,
    body: SingleChildScrollView(
      padding: const EdgeInsets.fromLTRB(20, 20, 20, 12),
      child: CmRequestBody(
        header: CmHeader(
            name: caller.name, subtitle: caller.line, mono: caller.lineIsId),
        warning: caller.warning,
        name: caller.name,
        permissions: _perms(),
      ),
    ),
    foot: CmRequestActions(onDecline: () {}, onAllow: () {}),
  ));
}

void main() {
  test('the abuse page is neode.sk/abuse, with nothing of the session', () async {
    expect(kNdAbuseReportUrl, 'https://neode.sk/abuse');
    final opened = <Uri>[];
    await openNdAbuseReport(launch: (url) async {
      opened.add(url);
      return true;
    });
    expect(opened, [Uri.parse('https://neode.sk/abuse')]);
    expect(opened.single.hasQuery, isFalse);
    expect(opened.single.hasFragment, isFalse);
  });

  forBothThemes('the session card has Report abuse', (tester, b) async {
    var reports = 0;
    await pumpScreen(tester, _session(() => reports++),
        size: _cmSize, brightness: b);

    final link = find.widgetWithText(NdButton, 'Report abuse');
    expect(link, findsOneWidget);
    // Under Stop session, inside the window
    final stop = tester.getRect(find.widgetWithText(NdButton, 'Stop session'));
    final rect = tester.getRect(link);
    expect(rect.top, greaterThanOrEqualTo(stop.bottom));
    expect(rect.bottom, lessThanOrEqualTo(_cmSize.height));
    await shot(tester, 'client-cm-report-abuse', b);

    await tester.tap(link);
    await tester.pump();
    expect(reports, 1);
  });

  forBothThemes('the request has Report abuse under Decline and Allow',
      (tester, b) async {
    var reports = 0;
    await pumpScreen(tester, _request(() => reports++),
        size: _cmSize, brightness: b);

    final link = find.widgetWithText(NdButton, 'Report abuse');
    expect(link, findsOneWidget);
    final decline =
        tester.getRect(find.widgetWithText(NdButton, translate('Decline')));
    expect(tester.getRect(link).top, greaterThanOrEqualTo(decline.bottom));
    expect(tester.getRect(link).bottom, lessThanOrEqualTo(_cmSize.height));
    await shot(tester, 'client-cm-request-report-abuse', b);

    await tester.tap(link);
    await tester.pump();
    expect(reports, 1);
    // The request focuses its first control after a zero timer.
    await tester.pump(Duration.zero);
  });
}

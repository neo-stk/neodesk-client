// A computer's row menu and More ways to connect named the same actions
// differently: "Transfer file" and "Transfer files only", "TCP tunneling"
// and "Open a TCP tunnel" (neodeskapp/neodesk#416). Both take the names
// from connectWayLabel now, and the row menu's terminal as administrator is
// worded like them (neodeskapp/neodesk#456). The row menu needs the client core to build,
// so this reads its code, as settings_search_test.dart does.

import 'dart:io';

import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart'
    show ConnectWay, connectWayLabel, terminalAsAdminLabel;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

/// The body of the method [name] in [code], up to the next annotation.
String _method(String code, String name) {
  final start = code.indexOf(name);
  expect(start, greaterThanOrEqualTo(0), reason: name);
  final end = code.indexOf('@protected', start);
  return code.substring(start, end < 0 ? code.length : end);
}

void main() {
  test('each way to connect has one name', () {
    useLanguage('en');
    expect([for (final w in ConnectWay.values) connectWayLabel(w)], [
      'Transfer files only',
      'View the camera',
      'Open a terminal (beta)',
      'Open a TCP tunnel',
    ]);
    useLanguage('de');
    expect([for (final w in ConnectWay.values) connectWayLabel(w)], [
      'Nur Dateien übertragen',
      'Kamera ansehen',
      'Terminal öffnen (Beta)',
      'TCP-Tunnel öffnen',
    ]);
  });

  test('the terminal as administrator is worded like the terminal', () {
    useLanguage('en');
    expect(terminalAsAdminLabel(), 'Open a terminal as administrator (beta)');
    useLanguage('de');
    expect(terminalAsAdminLabel(), 'Terminal als Administrator öffnen (Beta)');
    final row = File('lib/common/widgets/peer_card.dart').readAsStringSync();
    expect(_method(row, 'MenuEntryBase<String> _terminalRunAsAdminAction'),
        contains('terminalAsAdminLabel()'));
  });

  test('the row menu names its actions as More ways to connect does', () {
    final row = File('lib/common/widgets/peer_card.dart').readAsStringSync();
    final page =
        File('lib/desktop/pages/connection_page.dart').readAsStringSync();
    final moreWays = page.substring(
        page.indexOf('> _ways('), page.indexOf('void onConnect('));
    for (final (method, way) in [
      ('MenuEntryBase<String> _transferFileAction', 'files'),
      ('MenuEntryBase<String> _viewCameraAction', 'camera'),
      ('MenuEntryBase<String> _terminalAction', 'terminal'),
      ('MenuEntryBase<String> _tcpTunnelingAction', 'tunnel'),
    ]) {
      expect(_method(row, method), contains('connectWayLabel(ConnectWay.$way)'),
          reason: method);
      expect(moreWays, contains('connectWayLabel(ConnectWay.$way)'),
          reason: way);
    }
  });
}

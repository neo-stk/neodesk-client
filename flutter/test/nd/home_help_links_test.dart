// The Help links of Home's cards open NeoDesk's docs: the macOS permission
// card and the SELinux card on Linux opened rustdesk.com.

import 'dart:io';

import 'package:flutter_test/flutter_test.dart';

void main() {
  final home =
      File('lib/desktop/pages/desktop_home_page.dart').readAsStringSync();

  test('no card on Home links to rustdesk.com', () {
    expect(home, isNot(contains('rustdesk.com')));
    expect(home, isNot(contains("translate('doc_mac_permission')")));
  });

  test('the macOS and SELinux cards open their docs pages', () {
    expect(home, contains('ndDocsUrl(kNdMacPermissionsDocs)'));
    expect(home, contains('ndDocsUrl(kNdSelinuxDocs)'));
  });
}

// View license opens the file the package brings, and the AGPL's page when
// that can't work.

import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('the licence file is in the app folder of each system', () {
    expect(
        licenceFilePath(r'C:\Program Files\NeoDesk Desktop\neodesk.exe',
            macOS: false),
        r'C:\Program Files\NeoDesk Desktop\THIRD-PARTY-LICENSES.txt');
    expect(licenceFilePath('/usr/share/neodesk/neodesk', macOS: false),
        '/usr/share/neodesk/THIRD-PARTY-LICENSES.txt');
    expect(
        licenceFilePath(
            '/Applications/NeoDesk Desktop.app/Contents/MacOS/NeoDesk Desktop',
            macOS: true),
        '/Applications/NeoDesk Desktop.app/Contents/Resources/THIRD-PARTY-LICENSES.txt');
  });

  Future<List<String>> open(String path,
      {required bool exists, bool opens = true}) async {
    final asked = <String>[];
    await openLicences(path, exists: (_) => exists, launch: (uri) async {
      asked.add(uri.toString());
      return opens;
    });
    return asked;
  }

  const agpl = 'https://www.gnu.org/licenses/agpl-3.0.html';

  test('the file is opened, the page only without it', () async {
    const windows = r'C:\Program Files\N\THIRD-PARTY-LICENSES.txt';
    expect(await open(windows, exists: true),
        ['file:///C:/Program%20Files/N/THIRD-PARTY-LICENSES.txt']);
    expect(await open('/usr/share/neodesk/x.txt', exists: false), [agpl]);
    expect(await open('/x.txt', exists: true, opens: false),
        ['file:///x.txt', agpl]);
  });
}

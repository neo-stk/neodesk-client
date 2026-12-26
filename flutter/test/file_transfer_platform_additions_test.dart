import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  // #515: the file transfer window used to read the other device's
  // platform_additions only on the screen and camera connections, so it never
  // saw nd_skip_unreadable and left a folder's hidden files behind unless the
  // pane showed them. The file transfer connection must carry it too.
  test('file transfer carries the other device platform_additions', () {
    expect(connTypeHasPlatformAdditions(ConnType.fileTransfer), isTrue);
  });

  test('the screen and camera connections still carry it', () {
    expect(connTypeHasPlatformAdditions(ConnType.defaultConn), isTrue);
    expect(connTypeHasPlatformAdditions(ConnType.viewCamera), isTrue);
  });

  test('connections without a peer_info platform_additions do not', () {
    expect(connTypeHasPlatformAdditions(ConnType.terminal), isFalse);
    expect(connTypeHasPlatformAdditions(ConnType.portForward), isFalse);
    expect(connTypeHasPlatformAdditions(ConnType.rdp), isFalse);
  });
}

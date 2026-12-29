// "Share app activity with the server" starts off (neodeskapp/neodesk#420):
// the switch shows what the app does, which shares activity only while the
// option is Y (src/telemetry.rs).

import 'package:flutter_hbb/common/app_activity.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('unset shows off after install', () {
    expect(appActivityShownOn(''), isFalse);
  });

  test('the person\'s or the server\'s choice shows as it was made', () {
    expect(appActivityShownOn('Y'), isTrue);
    expect(appActivityShownOn('N'), isFalse);
  });

  test('turning it on stores Y, which the app takes as on', () {
    expect(appActivityValue(true), 'Y');
    expect(appActivityValue(false), 'N');
    expect(appActivityShownOn(appActivityValue(true)), isTrue);
    expect(appActivityShownOn(appActivityValue(false)), isFalse);
  });

  test('the idle time switch says that a move turned it off, until it is on again',
      () {
    expect(idleTimeEndedByMove(on: '', server: 'moved'), isTrue);
    expect(idleTimeEndedByMove(on: 'Y', server: 'moved'), isFalse);
    expect(idleTimeEndedByMove(on: '', server: ''), isFalse);
    expect(idleTimeEndedByMove(on: '', server: 'key of a server'), isFalse);
  });
}

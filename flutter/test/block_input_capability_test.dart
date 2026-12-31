import 'package:flutter_hbb/common/widgets/toolbar.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_test/flutter_test.dart';

// #1544: the More menu offered "Block user input" on a controlled Windows
// computer even when it had no administrator rights there, so the block
// silently did nothing. The controlled side now announces whether it can block
// (can_block_input); the viewer greys the entry with a reason when it says no.

BlockInputMenuDecision decide(Map<String, dynamic> platformAdditions,
        {bool isDefaultConn = true,
        bool keyboard = true,
        bool hasBlockInputPermission = true,
        String platform = kPeerPlatformWindows}) =>
    blockInputMenuDecision(
      isDefaultConn: isDefaultConn,
      keyboard: keyboard,
      hasBlockInputPermission: hasBlockInputPermission,
      platform: platform,
      platformAdditions: platformAdditions,
    );

void main() {
  test('greyed with a reason when the peer says it cannot block input', () {
    final d = decide({kPlatformAdditionsCanBlockInput: false});
    expect(d.show, isTrue);
    expect(d.enabled, isFalse);
    expect(d.disabledReason, 'block-input-needs-admin-tip');
  });

  test('enabled when the peer says it can block input', () {
    final d = decide({kPlatformAdditionsCanBlockInput: true});
    expect(d.show, isTrue);
    expect(d.enabled, isTrue);
    expect(d.disabledReason, isNull);
  });

  test('enabled for an older peer that does not announce the capability', () {
    final d = decide({});
    expect(d.show, isTrue);
    expect(d.enabled, isTrue);
    expect(d.disabledReason, isNull);
  });

  test('hidden off Windows, without keyboard, permission, or on a sub session',
      () {
    expect(decide({}, platform: kPeerPlatformLinux).show, isFalse);
    expect(decide({}, platform: kPeerPlatformMacOS).show, isFalse);
    expect(decide({}, keyboard: false).show, isFalse);
    expect(decide({}, hasBlockInputPermission: false).show, isFalse);
    expect(decide({}, isDefaultConn: false).show, isFalse);
  });
}

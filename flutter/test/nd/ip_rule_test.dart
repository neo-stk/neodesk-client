import 'package:flutter_hbb/common/widgets/dialog.dart' show isIpRule;
import 'package:flutter_test/flutter_test.dart';

/// An entry of the list of blocked addresses that the app takes but can't
/// read would block nobody, without a word.
void main() {
  test('a list of addresses takes only what the check reads', () {
    for (final rule in [
      '192.0.2.7',
      '10.0.0.0/8',
      '0.0.0.0/0',
      '2001:db8::7',
      '2001:db8:1::/48',
      '::/0',
      '::ffff:192.0.2.0/120',
    ]) {
      expect(isIpRule(rule), isTrue, reason: rule);
    }
    for (final rule in [
      '192',
      '192.0.2',
      '192.0.2.256',
      '192.0.02.7',
      '192.0.2.7/33',
      '192.0.2.0/08',
      '192.0.2.1-9',
      '2001:db8:::1',
      '2001:db8::/129',
      'fe80::1%eth0',
      'office.example.com',
    ]) {
      expect(isIpRule(rule), isFalse, reason: rule);
    }
  });
}

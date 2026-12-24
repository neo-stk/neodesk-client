// The trusted devices table: how long each device stays trusted.

import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart' show TrustedDevice;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

TrustedDevice _trusted(DateTime at) => TrustedDevice.fromJson({
      'key': [1, 2, 3],
      'time': at.millisecondsSinceEpoch,
      'id': '123456789',
      'name': 'anna',
      'platform': 'Windows',
    });

void main() {
  tearDown(() => NdFormat.debugFormats = null);

  test('the column "Days remaining" shows whole days', () {
    useLanguage('en');
    NdFormat.debugFormats = const NdFormats('en_GB');
    final now = DateTime(2026, 12, 2, 12);
    // Trusted for 90 days: an hour after it was trusted, 89 whole days are left
    expect(
        _trusted(now.subtract(const Duration(hours: 1)))
            .daysRemaining(now: now),
        '89');
    expect(
        _trusted(now.subtract(const Duration(days: 89, hours: 1)))
            .daysRemaining(now: now),
        '0');
    expect(
        _trusted(now.subtract(const Duration(days: 120)))
            .daysRemaining(now: now),
        '0');
  });
}

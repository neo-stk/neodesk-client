// The client's formats (lib/common/nd_format.dart) in the regions the
// standard names, with the system clock on 12-hour and 24-hour.

import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  final at = DateTime(2026, 12, 2, 14, 3, 5);

  void use(String locale, {bool always24h = false}) =>
      NdFormat.debugFormats = NdFormats(locale, alwaysUse24h: always24h);

  setUp(() => useLanguage('en'));
  tearDown(() => NdFormat.debugFormats = null);

  group('the system locale', () {
    test('keeps a region intl knows and drops one it does not', () {
      expect(NdFormat.resolve('en_US'), 'en_US');
      expect(NdFormat.resolve('en-GB'), 'en_GB');
      expect(NdFormat.resolve('de_CH'), 'de_CH');
      expect(NdFormat.resolve('de_DE'), 'de');
      expect(NdFormat.resolve('ja_JP'), 'ja');
    });

    test('English without a known region is en_GB, never en_US', () {
      expect(NdFormat.resolve('en'), 'en_GB');
      expect(NdFormat.resolve('en_DE'), 'en_GB');
      expect(NdFormat.resolve('und'), 'en_GB');
    });
  });

  group('dates and times', () {
    test('en_US', () {
      use('en_US');
      expect(NdFormat.date(at), 'Dec 2, 2026');
      expect(NdFormat.time(at), '2:03 PM');
      expect(NdFormat.dateTime(at), 'Dec 2, 2026, 2:03 PM');
      expect(NdFormat.wallClock('08:00'), '8:00 AM');
    });

    test('en_US with the system on 24-hour', () {
      use('en_US', always24h: true);
      expect(NdFormat.time(at), '14:03');
      expect(NdFormat.dateTime(at), 'Dec 2, 2026, 14:03');
      expect(NdFormat.wallClock('08:00'), '08:00');
    });

    test('en_GB', () {
      use('en_GB');
      expect(NdFormat.date(at), '2 Dec 2026');
      expect(NdFormat.time(at), '14:03');
      expect(NdFormat.dateTime(at), '2 Dec 2026, 14:03');
      expect(NdFormat.wallClock('8:00'), '08:00');
    });

    test('de, 12-hour switch off and on', () {
      for (final always24h in [false, true]) {
        use('de', always24h: always24h);
        expect(NdFormat.date(at), '02.12.2026');
        expect(NdFormat.time(at), '14:03');
        expect(NdFormat.dateTime(at), '02.12.2026, 14:03');
      }
    });

    test('ja', () {
      for (final always24h in [false, true]) {
        use('ja', always24h: always24h);
        expect(NdFormat.date(at), '2026/12/02');
        expect(NdFormat.time(at), '14:03');
        expect(NdFormat.dateTime(at), '2026/12/02 14:03');
      }
    });

    test('month names come from the region, not from a lang file', () {
      use('fr');
      expect(NdFormat.date(DateTime(2026, 3, 3)), '3 mars 2026');
      use('en_GB');
      expect(NdFormat.date(DateTime(2026, 3, 3)), '3 Mar 2026');
    });
  });

  group('numbers and percent', () {
    test('separators follow the region', () {
      use('en_US');
      expect(NdFormat.number(1234567), '1,234,567');
      expect(NdFormat.percent(62), '62%');
      use('de');
      expect(NdFormat.number(1234567), '1.234.567');
      expect(NdFormat.number(1.25, maxFractionDigits: 1), '1,3');
      expect(NdFormat.percent(62), '62 %');
      use('ja');
      expect(NdFormat.number(1234567), '1,234,567');
      expect(NdFormat.percent(62), '62%');
    });
  });

  group('sizes', () {
    test('decimal units, no decimals for B and kB, one from MB up', () {
      use('en_GB');
      expect(NdFormat.bytes(0), '0 B');
      expect(NdFormat.bytes(512), '512 B');
      expect(NdFormat.bytes(999), '999 B');
      expect(NdFormat.bytes(1000), '1 kB');
      expect(NdFormat.bytes(742300), '742 kB');
      expect(NdFormat.bytes(999600), '1 MB');
      expect(NdFormat.bytes(3000000), '3 MB');
      expect(NdFormat.bytes(50000000), '50 MB');
      expect(NdFormat.bytes(1500000000), '1.5 GB');
      expect(NdFormat.bytes(2e12), '2 TB');
    });

    test('the decimal separator is the region\'s', () {
      use('de');
      expect(NdFormat.bytes(1500000000), '1,5 GB');
      use('ja');
      expect(NdFormat.bytes(1500000000), '1.5 GB');
      use('en_US');
      expect(NdFormat.bytes(1500000000), '1.5 GB');
    });
  });

  group('rates', () {
    test('network rates in bits per second', () {
      use('en_GB');
      expect(NdFormat.bitRate(0), '0 bit/s');
      expect(NdFormat.bitRate(850000), '850 kbit/s');
      expect(NdFormat.bitRate(12500000), '12.5 Mbit/s');
      expect(NdFormat.bitRate(1e9), '1 Gbit/s');
      use('de');
      expect(NdFormat.bitRate(12500000), '12,5 Mbit/s');
    });

    test('file transfer speed in bytes per second', () {
      use('en_US');
      expect(NdFormat.byteRate(742000), '742 kB/s');
      expect(NdFormat.byteRate(1500000), '1.5 MB/s');
      use('ja');
      expect(NdFormat.byteRate(1500000), '1.5 MB/s');
    });

    test('milliseconds with a space', () {
      use('en_GB');
      expect(NdFormat.ms(35), '35 ms');
      use('de');
      expect(NdFormat.ms(1200), '1.200 ms');
    });
  });

  group('durations', () {
    test('the two largest non-zero units in the app language', () {
      use('en_US');
      expect(NdFormat.duration(const Duration(hours: 2, minutes: 5)),
          '2 hr 5 min');
      expect(NdFormat.duration(const Duration(days: 3, hours: 4, minutes: 9)),
          '3 days 4 hr');
      expect(
          NdFormat.duration(const Duration(days: 1, hours: 1)), '1 day 1 hr');
      expect(NdFormat.duration(const Duration(seconds: 45)), '45 sec');
      expect(NdFormat.duration(Duration.zero), '0 sec');
      useLanguage('de');
      use('de');
      expect(NdFormat.duration(const Duration(hours: 2, minutes: 5)),
          '2 Std. 5 Min.');
      useLanguage('ja');
      use('ja');
      expect(
          NdFormat.duration(const Duration(hours: 2, minutes: 5)), '2 時間 5 分');
    });

    test('the number in a duration follows the region', () {
      use('de');
      expect(NdFormat.duration(const Duration(days: 1200)), '1.200 days');
    });

    test('running clocks are H:MM:SS, or M:SS under an hour', () {
      expect(NdFormat.clock(const Duration(hours: 1, minutes: 2, seconds: 3)),
          '1:02:03');
      expect(NdFormat.clock(const Duration(minutes: 4, seconds: 7)), '4:07');
      expect(NdFormat.clock(Duration.zero), '0:00');
    });
  });
}

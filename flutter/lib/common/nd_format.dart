// The one place where the client writes dates, times, numbers, percent,
// sizes, rates and durations for people.
//
// Formats follow the operating system: its region decides date order,
// month names, digits and separators, its 12h/24h switch the clock. The
// words around a value (labels, "Connected for {}", the unit names of a
// duration) follow the app language through the lang files.
//
// Nothing outside this file formats a value with toStringAsFixed,
// DateTime.toString or hand-built "HH:mm" text; test/nd/format_guard_test.dart
// checks the NeoDesk files for it.

import 'dart:ui' show Locale, PlatformDispatcher;

import 'package:flutter/foundation.dart' show visibleForTesting;
import 'package:intl/date_symbol_data_local.dart' show initializeDateFormatting;
import 'package:intl/date_symbols.dart' show DateSymbols;
import 'package:intl/intl.dart';

import '../common.dart' show translate;

/// The system's formats: an intl locale name ("en_GB", "de", "ja") and
/// whether the system asks for the 24-hour clock everywhere.
class NdFormats {
  const NdFormats(this.locale, {this.alwaysUse24h = false});

  final String locale;

  /// The system's "24-hour time" switch. Off means the region's own clock,
  /// not 12-hour: de and en_GB read 24-hour either way.
  final bool alwaysUse24h;
}

class NdFormat {
  NdFormat._();

  /// Formats to use instead of the system's, for tests.
  @visibleForTesting
  static NdFormats? debugFormats;

  static bool _initialised = false;
  static final _cache = <String, DateFormat>{};

  /// The formats in use now.
  static NdFormats get current {
    final f = debugFormats;
    if (f != null) {
      return NdFormats(resolve(f.locale), alwaysUse24h: f.alwaysUse24h);
    }
    final d = PlatformDispatcher.instance;
    return NdFormats(resolve(_tag(d.locale)),
        alwaysUse24h: d.alwaysUse24HourFormat);
  }

  static String _tag(Locale l) => [
        l.languageCode,
        if ((l.countryCode ?? '').isNotEmpty) l.countryCode
      ].join('_');

  /// The intl locale for a system locale: the language with its region
  /// when intl knows it, else the language alone. English without a
  /// region intl knows is en_GB, never en_US. Unknown languages get en_GB.
  static String resolve(String tag) {
    _init();
    final parts = tag.replaceAll('-', '_').split('_');
    final lang = parts.first.toLowerCase();
    final region = parts.length > 1 ? parts.last.toUpperCase() : '';
    bool known(String l) =>
        DateFormat.localeExists(l) && NumberFormat.localeExists(l);
    if (region.isNotEmpty && known('${lang}_$region')) return '${lang}_$region';
    if (lang == 'en') return 'en_GB';
    if (known(lang)) return lang;
    return 'en_GB';
  }

  /// Loads intl's date symbols for every locale it has; main() calls it
  /// before the first frame. Flutter's localizations add their own copy
  /// of the locales they support later, which differs only in spaces.
  static void init() => _init();

  static void _init() {
    if (_initialised) return;
    // The work is done before the future returns.
    initializeDateFormatting();
    _initialised = true;
  }

  // intl puts a narrow no-break space before AM/PM; Flutter's copy of the
  // date symbols has a plain space, and many fonts lack the narrow one.
  static String _spaces(String s) => s.replaceAll('\u202f', ' ');

  static DateFormat _date(String key, String Function(DateSymbols s) pattern) {
    _init();
    final f = current;
    final id = '${f.locale}|${f.alwaysUse24h}|$key';
    return _cache.putIfAbsent(id, () {
      final symbols = DateFormat('', f.locale).dateSymbols;
      return DateFormat(pattern(symbols), f.locale);
    });
  }

  static String _timePattern(DateSymbols s) => current.alwaysUse24h
      ? DateFormat.Hm(current.locale).pattern!
      : s.TIMEFORMATS[3];

  /// "2 Dec 2026" (en_GB), "Dec 2, 2026" (en_US), "02.12.2026" (de),
  /// "2026/12/02" (ja).
  static String date(DateTime d) =>
      _spaces(_date('date', (s) => s.DATEFORMATS[2]).format(d));

  /// "14:03" or "2:03 PM", as the system's clock reads.
  static String time(DateTime d) =>
      _spaces(_date('time', _timePattern).format(d));

  /// A wall clock value stored as 24-hour "HH:MM" text ("08:00", a
  /// schedule's start), as the system's clock reads it: "08:00" or
  /// "8:00 AM". Text that isn't "H:MM" or "HH:MM" comes back as it is.
  static String wallClock(String hhmm) {
    final m = RegExp(r'^(\d{1,2}):(\d{2})$').firstMatch(hhmm.trim());
    if (m == null) return hhmm;
    final h = int.parse(m.group(1)!);
    final min = int.parse(m.group(2)!);
    if (h > 24 || min > 59) return hhmm;
    return time(DateTime(2000, 1, 1, h % 24, min));
  }

  /// "2 Dec 2026, 14:03", "Dec 2, 2026, 2:03 PM", "2026/12/02 14:03".
  static String dateTime(DateTime d) {
    _init();
    final symbols = DateFormat('', current.locale).dateSymbols;
    return symbols.DATETIMEFORMATS[2]
        .replaceFirst('{1}', date(d))
        .replaceFirst('{0}', time(d));
  }

  /// A whole or decimal number with the region's separators: "1,234",
  /// "1.234,5". At most [maxFractionDigits] decimals.
  static String number(num n, {int maxFractionDigits = 0}) {
    final f = NumberFormat.decimalPattern(current.locale)
      ..minimumFractionDigits = 0
      ..maximumFractionDigits = maxFractionDigits;
    return f.format(n);
  }

  /// [percent] from 0 to 100: "62%" (en), "62 %" (de).
  static String percent(num percent) =>
      NumberFormat.percentPattern(current.locale).format(percent / 100);

  static String _scaled(num value, List<String> units, int wholeUnits) {
    var v = value.toDouble();
    if (v.isNaN || v.isInfinite || v < 0) v = 0;
    var i = 0;
    while (i < units.length - 1) {
      final digits = i < wholeUnits ? 0 : 1;
      final rounded = (v * _pow10(digits)).round() / _pow10(digits);
      if (rounded < 1000) break;
      v /= 1000;
      i++;
    }
    return '${number(v, maxFractionDigits: i < wholeUnits ? 0 : 1)} ${units[i]}';
  }

  static int _pow10(int digits) => digits == 0 ? 1 : 10;

  /// A size in decimal units: "512 B", "742 kB", "1.5 GB". No decimals for
  /// B and kB, at most one from MB up.
  static String bytes(num bytes) =>
      _scaled(bytes, const ['B', 'kB', 'MB', 'GB', 'TB'], 2);

  /// A file transfer speed: "742 kB/s", "1.5 MB/s".
  static String byteRate(num bytesPerSecond) =>
      _scaled(bytesPerSecond, const ['B/s', 'kB/s', 'MB/s', 'GB/s'], 2);

  /// A network rate in bits per second: "850 kbit/s", "12.5 Mbit/s".
  static String bitRate(num bitsPerSecond) =>
      _scaled(bitsPerSecond, const ['bit/s', 'kbit/s', 'Mbit/s', 'Gbit/s'], 2);

  /// Milliseconds: "35 ms".
  static String ms(num milliseconds) => '${number(milliseconds)} ms';

  static String _word(String key) => translate(key);

  /// Elapsed or remaining time in its two largest non-zero units, with
  /// the app language's short unit names: "2 hr 5 min", "3 days 4 hr",
  /// "45 sec". Under a second reads "0 sec".
  static String duration(Duration d) {
    if (d.isNegative) d = Duration.zero;
    final parts = <String>[];
    void add(int n, String key) {
      if (n == 0 || parts.length == 2) return;
      parts.add(_word(key).replaceFirst('{}', number(n)));
    }

    add(d.inDays, d.inDays == 1 ? 'nd-dur-day' : 'nd-dur-days');
    add(d.inHours % 24, 'nd-dur-hr');
    add(d.inMinutes % 60, 'nd-dur-min');
    add(d.inSeconds % 60, 'nd-dur-sec');
    if (parts.isEmpty) return _word('nd-dur-sec').replaceFirst('{}', number(0));
    return parts.join(' ');
  }

  /// A running clock: "1:02:03", or "4:07" under an hour.
  static String clock(Duration d) {
    if (d.isNegative) d = Duration.zero;
    final h = d.inHours;
    final m = d.inMinutes % 60;
    final s = (d.inSeconds % 60).toString().padLeft(2, '0');
    if (h == 0) return '$m:$s';
    return '$h:${m.toString().padLeft(2, '0')}:$s';
  }
}

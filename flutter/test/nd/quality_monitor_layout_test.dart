// The quality monitor's panel over a remote session in every language:
// each label and value shows whole, on one line and at the text size of
// the rest, from a wide desktop window down to a phone.

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common/widgets/overlay.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_localizations/flutter_localizations.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

/// The widest values the monitor shows: two displays, a fast link.
QualityMonitorData _data() => QualityMonitorData()
  ..speedBps = 123400000
  ..fps = [60, 60]
  ..delayMs = 135
  ..targetBitrateKbps = 40000
  ..codecFormat = 'H265'
  ..chroma = '4:4:4';

/// Where the remote page puts it: 10 from the top right of the session.
/// The key builds it anew in each language.
Widget _session(String lang) => Stack(children: [
      Positioned(
          top: 10,
          right: 10,
          child: QualityMonitorTable(_data(), key: ValueKey(lang))),
    ]);

void main() {
  setUp(() => NdFormat.debugFormats = const NdFormats('en_GB'));
  tearDown(() => NdFormat.debugFormats = null);

  for (final size in const [Size(1024, 640), Size(360, 640)]) {
    testWidgets('every label whole at ${size.width.toInt()} wide',
        (tester) async {
      final cut = <String>[];
      for (final lang in langCodes()) {
        // Flutter has no localizations for some (eo, kz); a system in
        // English shows those texts too.
        final system = Locale(lang);
        await pumpScreen(tester, _session(lang),
            size: size,
            lang: lang,
            systemLocale: GlobalMaterialLocalizations.delegate.isSupported(system)
                ? system
                : const Locale('en'));
        final panel = find.byType(QualityMonitorTable);
        final fontSize =
            DefaultTextStyle.of(tester.element(panel)).style.fontSize;
        final texts = tester
            .renderObjectList<RenderParagraph>(
                find.descendant(of: panel, matching: find.byType(RichText)))
            .toList();
        expect(texts, hasLength(12), reason: lang);
        for (final p in texts) {
          final text = p.text.toPlainText();
          final whole = p.getMaxIntrinsicWidth(double.infinity);
          if (whole > p.size.width + 0.5 || p.didExceedMaxLines) {
            cut.add('$lang "$text": ${whole.toStringAsFixed(1)} wide '
                'in ${p.size.width.toStringAsFixed(1)}');
          } else if (p.text.style?.fontSize != fontSize) {
            cut.add('$lang "$text": shrunk to ${p.text.style?.fontSize}');
          }
        }
        final box = tester.getRect(panel);
        expect(box.left, greaterThanOrEqualTo(0), reason: '$lang off screen');
        if (const ['de', 'fi', 'hu', 'pl', 'ru', 'sq'].contains(lang) &&
            size.width > 400) {
          await shot(tester, 'quality-monitor-$lang', Brightness.dark);
        }
      }
      expect(cut, isEmpty);
    });
  }
}

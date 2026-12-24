// The quality monitor over a remote session: the Rust side sends numbers,
// the overlay writes them in the system's formats with translated labels.

import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common/widgets/overlay.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

class _FakeFFI implements FFI {
  @override
  dynamic noSuchMethod(Invocation invocation) => null;
}

// The model holds its session weakly, so the test keeps it
final _ffi = _FakeFFI();

QualityMonitorData _data() => QualityMonitorData()
  ..speedBps = 12500000
  ..fps = [30]
  ..delayMs = 35
  ..targetBitrateKbps = 4000
  ..codecFormat = 'VP9'
  ..chroma = '4:2:0';

void main() {
  tearDown(() => NdFormat.debugFormats = null);

  test('rates in bits per second and the delay with a space before ms', () {
    useLanguage('en');
    NdFormat.debugFormats = const NdFormats('en_GB');
    expect(qualityMonitorRows(_data()), [
      ('Speed', '12.5 Mbit/s'),
      ('FPS', '30'),
      ('Delay', '35 ms'),
      ('Target bitrate', '4 Mbit/s'),
      ('Codec', 'VP9'),
      ('Chroma', '4:2:0'),
    ]);
  });

  test('labels in the app language, numbers in the system region', () {
    useLanguage('de');
    NdFormat.debugFormats = const NdFormats('de');
    final rows = qualityMonitorRows(_data()..speedBps = 850000);
    expect(rows[0], ('Geschwindigkeit', '850 kbit/s'));
    expect(rows[2], ('Verzögerung', '35 ms'));
    expect(rows[3], ('Ziel-Bitrate', '4 Mbit/s'));
    expect(qualityMonitorRows(_data())[0].$2, '12,5 Mbit/s');
  });

  test('the delay reads 0 while no frames come, and unknown values are -', () {
    useLanguage('en');
    NdFormat.debugFormats = const NdFormats('en_GB');
    expect(qualityMonitorRows(_data()..fps = [0, 0])[2].$2, '0 ms');
    expect(qualityMonitorRows(_data()..fps = [0, 30])[1].$2, '0 30');
    expect(qualityMonitorRows(QualityMonitorData()).map((r) => r.$2),
        ['-', '-', '-', '-', '-', '-']);
  });

  test('the model reads the numbers the Rust side sends', () {
    final model = QualityMonitorModel(WeakReference(_ffi));
    model.updateQualityStatus({
      'speed_bps': '12500000',
      'fps': '',
      'delay': '35',
      'target_bitrate': '4000',
      'codec_format': 'AV1',
      'chroma': '',
    });
    expect(model.data.speedBps, 12500000);
    expect(model.data.delayMs, 35);
    expect(model.data.targetBitrateKbps, 4000);
    expect(model.data.codecFormat, 'AV1');
  });
}

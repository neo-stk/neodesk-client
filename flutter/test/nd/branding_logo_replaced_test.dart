// A new logo in the settings reaches the windows of other processes: they
// load the branding again only when one of its options changed.

import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Options extends Fake implements RustdeskImpl {
  final saved = <String, String>{};

  @override
  Future<void> mainSetLocalOption(
      {required String key, required String value, dynamic hint}) async {
    saved[key] = value;
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('another window sees that the logo was replaced', () async {
    final dir = Directory.systemTemp.createTempSync('branding-logo');
    addTearDown(() => dir.deleteSync(recursive: true));
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
            const MethodChannel('plugins.flutter.io/path_provider'),
            (_) async => dir.path);
    final options = _Options();
    platformFFI.setBindingForTesting(options);
    String read(String key) => options.saved[key] ?? '';
    final picture = File('${dir.path}/picture.png')..writeAsBytesSync([1]);

    final settings = BrandingModel(readOption: read);
    expect(await settings.setLogoFromPath(picture.path), isNull);
    final other = BrandingModel(readOption: read);
    await pumpEventQueue();
    final first = other.logoPath.value;
    expect(first, isNotEmpty);

    // The name of the file has the time in it
    while (DateTime.now().millisecondsSinceEpoch <=
        File(first).lastModifiedSync().millisecondsSinceEpoch) {}
    expect(await settings.setLogoFromPath(picture.path), isNull);
    expect(other.reloadIfSaved(), isTrue);
    await pumpEventQueue();
    expect(other.logoPath.value, settings.logoPath.value);
    expect(other.logoPath.value, isNot(first));

    await settings.removeLogo();
    expect(other.reloadIfSaved(), isTrue);
    expect(other.hasLogo.value, isFalse);
  });
}

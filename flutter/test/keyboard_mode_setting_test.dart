import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/desktop_setting_page.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _KeyboardBinding extends Fake implements RustdeskImpl {
  final writtenModes = <String>[];
  String? savedMode = kKeyLegacyMode;
  String supportedSources = "";
  String inputSource = 'Input source 2';

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name;

  @override
  String mainGetInputSource({dynamic hint}) => inputSource;

  @override
  String mainSupportedInputSource({dynamic hint}) => supportedSources;

  @override
  String mainGetUserDefaultOption({required String key, dynamic hint}) =>
      key == kOptionKeyboardMode ? kKeyMapMode : '';

  @override
  String mainSupportedHwdecodings({dynamic hint}) => '{}';

  @override
  bool mainIsOptionFixed({required String key, dynamic hint}) => false;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<String?> sessionGetKeyboardMode(
          {required SessionID sessionId, dynamic hint}) async =>
      savedMode;

  @override
  bool sessionIsKeyboardModeSupported(
          {required SessionID sessionId, required String mode, dynamic hint}) =>
      [kKeyMapMode, kKeyLegacyMode, kKeyTranslateMode, 'auto'].contains(mode);

  @override
  Future<void> sessionSetKeyboardMode(
      {required SessionID sessionId,
      required String value,
      dynamic hint}) async {
    writtenModes.add(value);
    savedMode = value;
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  testWidgets('Display settings show keyboard mode only with Input Source 1',
      (tester) async {
    final binding = _KeyboardBinding();
    platformFFI.setBindingForTesting(binding);
    final theme = NdTheme.theme(Brightness.light, desktop: true);
    Future<void> mount(String sourceList) async {
      binding.supportedSources = sourceList;
      await tester.pumpWidget(MaterialApp(
        key: ValueKey(sourceList),
        theme: theme,
        home: const Scaffold(
          body: SingleChildScrollView(child: DesktopDisplaySettings()),
        ),
      ));
      await tester.pumpAndSettle();
    }

    await mount('[["Input source 1","input_source_1_tip"],'
        '["Input source 2","input_source_2_tip"]]');
    expect(find.text('Keyboard mode'), findsOneWidget);
    await mount('[["Input source 2","input_source_2_tip"]]');
    expect(find.text('Keyboard mode'), findsNothing);
  });

  test('returning to Input Source 1 restores the saved mode', () async {
    isTest = true;
    final binding = _KeyboardBinding()..savedMode = kKeyTranslateMode;
    platformFFI.setBindingForTesting(binding);
    stateGlobal.getInputSource(force: true);
    await initGlobalFFI();

    await gFFI.inputModel.updateKeyboardMode();
    expect(gFFI.inputModel.keyboardMode, kKeyMapMode);
    expect(binding.savedMode, kKeyTranslateMode);

    binding.inputSource = 'Input source 1';
    stateGlobal.getInputSource(force: true);
    await gFFI.inputModel.updateKeyboardMode();
    expect(gFFI.inputModel.keyboardMode, kKeyTranslateMode);
    expect(binding.writtenModes, isEmpty);
  });

  test('Input Source 1 keeps an existing automatic mode', () async {
    isTest = true;
    final binding = _KeyboardBinding()
      ..inputSource = 'Input source 1'
      ..savedMode = 'auto';
    platformFFI.setBindingForTesting(binding);
    stateGlobal.getInputSource(force: true);
    await initGlobalFFI();

    await gFFI.inputModel.updateKeyboardMode();
    expect(gFFI.inputModel.keyboardMode, 'auto');
    expect(binding.writtenModes, isEmpty);
  });
}

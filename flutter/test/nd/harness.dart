// Shared setup for the NeoDesk widget tests and screenshots.
//
// - Loads the fonts pubspec.yaml declares (Plex, Funnel Display, the icon
//   fonts) so text and icons render as in the app.
// - Translates with src/lang/<code>.rs, the same tables the Rust side uses,
//   falling back to English and then to the key, and keeps a log of what
//   it looked up (translationLog).
// - pumpScreen() builds a screen with the app's locale setup: the
//   language's locale with the app's supportedLocales, so Arabic and
//   Hebrew lay out right to left as they do on a system in that language.
// - shot() pumps a screen at a window size in light or dark and, when
//   ND_SHOTS_DIR is set, writes it there as <name>-<theme>.png at 2x.

import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart'
    show supportedLocales, translateForTest;
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_localizations/flutter_localizations.dart';
import 'package:flutter_test/flutter_test.dart';

/// The font families of pubspec.yaml with their asset files.
Map<String, List<String>> _pubspecFonts() {
  final families = <String, List<String>>{};
  String? family;
  for (final line in File('pubspec.yaml').readAsLinesSync()) {
    final f = RegExp(r'^\s*- family:\s*(\S+)').firstMatch(line);
    final a = RegExp(r'^\s*- asset:\s*(\S+\.(?:ttf|otf))').firstMatch(line);
    if (f != null) {
      family = f.group(1)!;
      families[family] = [];
    } else if (a != null && family != null) {
      families[family]!.add(a.group(1)!);
    }
  }
  return families;
}

bool _fontsLoaded = false;

Future<void> loadNdFonts() async {
  if (_fontsLoaded) return;
  for (final e in _pubspecFonts().entries) {
    final loader = FontLoader(e.key);
    for (final f in e.value) {
      final bytes = File(f).readAsBytesSync();
      loader.addFont(Future.value(ByteData.view(bytes.buffer)));
    }
    await loader.load();
  }
  // Material Icons, for widgets that still use Icons.*.
  final root = Platform.environment['FLUTTER_ROOT'];
  if (root != null) {
    final f = File(
        '$root/bin/cache/artifacts/material_fonts/MaterialIcons-Regular.otf');
    if (f.existsSync()) {
      final loader = FontLoader('MaterialIcons');
      loader.addFont(
          Future.value(ByteData.view(f.readAsBytesSync().buffer)));
      await loader.load();
    }
  }
  await _loadScriptFonts();
  _fontsLoaded = true;
}

/// Plex has no Arabic or Hebrew; in the app the system's fonts of the
/// fallback list (Segoe UI, Noto Sans) draw them. Tests see no system
/// fonts, so Noto's are loaded under those names when the machine has
/// them (fonts-noto-core on Ubuntu). Without them the two scripts show
/// as boxes.
Future<void> _loadScriptFonts() async {
  const dirs = [
    '/usr/share/fonts/truetype/noto',
    '/usr/share/fonts/opentype/noto',
  ];
  const families = {
    'Segoe UI': 'NotoSansArabic-',
    'Noto Sans': 'NotoSansHebrew-',
  };
  for (final e in families.entries) {
    final files = [
      for (final d in dirs)
        if (Directory(d).existsSync())
          ...Directory(d).listSync().whereType<File>().where((f) =>
              f.uri.pathSegments.last.startsWith(e.value) &&
              f.path.endsWith('.ttf'))
    ];
    if (files.isEmpty) continue;
    final loader = FontLoader(e.key);
    for (final f in files) {
      loader.addFont(Future.value(ByteData.view(f.readAsBytesSync().buffer)));
    }
    await loader.load();
  }
}

Map<String, String> _readLang(String code) {
  final f = File('../src/lang/$code.rs');
  if (!f.existsSync()) return {};
  final text = f.readAsStringSync();
  final re = RegExp(r'^\s*\("((?:[^"\\]|\\.)*)",\s*"((?:[^"\\]|\\.)*)"\),',
      multiLine: true);
  final m = <String, String>{};
  for (final x in re.allMatches(text)) {
    String un(String s) => s
        .replaceAll(r'\"', '"')
        .replaceAll(r'\n', '\n')
        .replaceAll(r'\\', '\\');
    final v = un(x.group(2)!);
    if (v.isNotEmpty) m[un(x.group(1)!)] = v;
  }
  return m;
}

final _tables = <String, Map<String, String>>{};

/// The texts of src/lang/[code].rs ('en', 'de', 'fi', 'ar', ...).
Map<String, String> langTable(String code) =>
    _tables.putIfAbsent(code, () => _readLang(code));

/// The language files of src/lang by code, sorted, without the template.
List<String> langCodes() => [
      for (final f in Directory('../src/lang').listSync())
        if (f.path.endsWith('.rs') && !f.path.endsWith('template.rs'))
          f.uri.pathSegments.last.replaceAll('.rs', '')
    ]..sort();

/// The languages the app offers, code to name, from LANGS of src/lang.rs.
Map<String, String> clientLangs() {
  final src = File('../src/lang.rs').readAsStringSync();
  final block = src.substring(src.indexOf('pub const LANGS'));
  return {
    for (final m in RegExp(r'\("([a-z-]+)", "([^"]+)"\)')
        .allMatches(block.substring(0, block.indexOf('];'))))
      m[1]!: m[2]!,
  };
}

/// The code of the settings' Security page.
String securityPageCode() {
  final s = File('lib/desktop/pages/desktop_setting_page.dart')
      .readAsStringSync();
  return s.substring(
      s.indexOf('class _Safety extends'), s.indexOf('class _Network extends'));
}

/// The languages the screens are checked in: English, German, two with
/// long words and two written right to left.
const checkedLanguages = ['en', 'de', 'fi', 'hu', 'ar', 'he'];

/// What translate() looked up since the language last changed (or
/// [TranslationLog.clear]).
class TranslationLog {
  String language = 'en';

  /// Every text translate() gave.
  final texts = <String>{};

  /// Keys no table has: the app shows the key itself.
  final missing = <String>{};

  /// Keys the language's own file lacks: the app shows the English text.
  final english = <String>{};

  void clear() {
    texts.clear();
    missing.clear();
    english.clear();
  }
}

final translationLog = TranslationLog();

/// Translates like the Rust side for [lang], a file name of src/lang
/// without .rs.
void useLanguage(String lang) {
  final en = langTable('en');
  final table = lang == 'en' ? en : langTable(lang);
  if (translationLog.language != lang) {
    translationLog
      ..clear()
      ..language = lang;
  }
  translateForTest = (k) {
    final own = table[k];
    final v = own ?? en[k];
    if (v == null) {
      translationLog.missing.add(k);
    } else if (own == null) {
      translationLog.english.add(k);
    }
    final out = v ?? k;
    translationLog.texts.add(out);
    return out;
  };
}

String? get shotsDir => Platform.environment['ND_SHOTS_DIR'];

/// Builds [screen] in a window of [size] with the theme of [brightness]
/// (and an optional server [accent]) and keeps time still. [extra] adds
/// theme extensions, as the app does for its older widgets.
///
/// The texts are in [lang]. The layout follows [systemLocale], by default
/// [lang]'s: the app sets no locale of its own, so Flutter takes the
/// system's and lays out right to left for the right-to-left languages of
/// supportedLocales, whatever language the app's texts are in.
Future<void> pumpScreen(
  WidgetTester tester,
  Widget screen, {
  required Size size,
  Brightness brightness = Brightness.light,
  String? accent,
  String lang = 'en',
  Locale? systemLocale,
  Key? rootKey,
  List<ThemeExtension<dynamic>> Function(NdColors c)? extra,
}) async {
  await loadNdFonts();
  useLanguage(lang);
  NdTheme.setServerAccent(accent ?? '');
  NdTheme.setBrightnessForTest(brightness);
  tester.view.physicalSize = size * 2;
  tester.view.devicePixelRatio = 2;
  addTearDown(() {
    tester.view.resetPhysicalSize();
    tester.view.resetDevicePixelRatio();
    NdTheme.setServerAccent('');
  });
  // The boundary holds the whole app, so menus and dialogs in the
  // overlay are in the picture too.
  await tester.pumpWidget(
    RepaintBoundary(
      key: rootKey ?? const ValueKey('nd-shot'),
      child: MediaQuery(
        data: MediaQueryData(
            size: size, devicePixelRatio: 2, disableAnimations: true),
        child: MaterialApp(
          debugShowCheckedModeBanner: false,
          // As main.dart sets up GetMaterialApp.
          locale: systemLocale ?? Locale(lang),
          supportedLocales: supportedLocales,
          localizationsDelegates: const [
            GlobalMaterialLocalizations.delegate,
            GlobalWidgetsLocalizations.delegate,
            GlobalCupertinoLocalizations.delegate,
          ],
          theme: NdTheme.theme(brightness, desktop: true, extra: extra),
          home: Material(type: MaterialType.transparency, child: screen),
        ),
      ),
    ),
  );
  // SVG pictures and images decode outside the fake clock.
  await tester.runAsync(() => Future.delayed(const Duration(milliseconds: 50)));
  await tester.pump();
  await tester.runAsync(() => Future.delayed(const Duration(milliseconds: 50)));
  await tester.pump();
}

/// Puts [text] on the clipboard for the rest of the test.
void mockClipboard(WidgetTester tester, String text) {
  final messenger = tester.binding.defaultBinaryMessenger;
  messenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async =>
          call.method == 'Clipboard.getData' ? {'text': text} : null);
  addTearDown(() =>
      messenger.setMockMethodCallHandler(SystemChannels.platform, null));
}

/// Lets pictures from files (the hoster's icon) load and lay out; they
/// decode outside the fake clock.
Future<void> settleFileImages(WidgetTester tester) async {
  for (var i = 0; i < 4; i++) {
    await tester
        .runAsync(() => Future.delayed(const Duration(milliseconds: 100)));
    await tester.pump();
  }
}

/// Writes the current frame as <name>-<light|dark>.png (2x) into
/// ND_SHOTS_DIR when it is set.
Future<void> shot(WidgetTester tester, String name, Brightness b,
    {Key? rootKey}) async {
  final dir = shotsDir;
  if (dir == null) return;
  final theme = b == Brightness.dark ? 'dark' : 'light';
  final boundary = tester.renderObject<RenderRepaintBoundary>(
      find.byKey(rootKey ?? const ValueKey('nd-shot')));
  // Tests draw shadows hard; draw the real soft ones for the picture.
  debugDisableShadows = false;
  try {
    // Not awaited: it waits for a frame that only pump() produces here.
    // ignore: unawaited_futures
    tester.binding.reassembleApplication();
    await tester.pump();
    await tester.pump();
    await tester.runAsync(() async {
      final image = await boundary.toImage(pixelRatio: 2);
      final data = await image.toByteData(format: ui.ImageByteFormat.png);
      File('$dir/$name-$theme.png')
          .writeAsBytesSync(data!.buffer.asUint8List());
    });
  } finally {
    debugDisableShadows = true;
  }
}

/// Runs [body] once in light and once in dark.
void forBothThemes(
    String description, Future<void> Function(WidgetTester, Brightness) body) {
  for (final b in Brightness.values) {
    testWidgets('$description (${b.name})', (tester) {
      useLanguage('en');
      NdTheme.setBrightnessForTest(b);
      return body(tester, b);
    });
  }
}

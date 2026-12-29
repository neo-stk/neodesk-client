// The main screens in English, German, Finnish, Hungarian, Arabic and
// Hebrew (checkedLanguages): Home, the five Settings pages, the session
// toolbar, the connection window and its bar, the chat, the Companion's
// setup, Get help, Messages and My tickets, quick support, the first start
// and the install window. Arabic and Hebrew lay out right to left, as on a
// system in that language (harness.dart, pumpScreen).
//
// A screen fails when, in a language:
// - Flutter reports an overflow or another error while it lays out,
// - a text on it is a raw key ("nd-...", or a key no language file has)
//   or one of NeoDesk's own texts is missing from the language's file,
// - one of the app's texts is cut (ellipsised, or larger than its box),
// - a label that belongs on one line (tabs, segments, the settings
//   navigation, title bar, toolbar and Companion navigation, the search
//   placeholder) breaks onto two lines or leaves its row.
//
// With ND_SHOTS_DIR set it writes fit-<lang>-<screen>-light.png per screen.

import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart' show CmTabs;
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart'
    show SettingsNav;
import 'package:flutter_hbb/desktop/widgets/nd_toolbar_button.dart';
import 'package:flutter_hbb/onboarding/joining_view.dart' show formatNdId;
import 'package:flutter_hbb/onboarding/onboarding_service.dart'
    show FakeOnboardingService;
import 'package:flutter_test/flutter_test.dart';

import 'chat_window_test.dart' show chatShotSize, showConversation, withChat;
import 'cm_bar_test.dart' show cmBarScreen, cmBarSize, cmCardScreen, cmCardSize;
import 'cm_screens_test.dart' show cmConnectedScreen, cmRequestScreen, cmSize;
import 'companion_home_test.dart'
    show
        Home,
        settle,
        showCompanionHelp,
        showCompanionMessages,
        showCompanionTicketForm,
        showCompanionTickets,
        takeDown;
import 'fixtures.dart';
import 'companion_setup_test.dart'
    show companionSetupDoneScreen, companionSetupScreen, companionSetupSize;
import 'harness.dart';
import 'home_screens_test.dart' show homeScreen;
import 'onboarding_screens_test.dart' show firstStartScreen, joiningDoneScreen;
import 'quick_support_screens_test.dart'
    show qsSize, quickSupportScreen, quickSupportStates;
import 'settings_screens_test.dart'
    show installScreen, installSize, remoteToolbarScreen, settingsGroups,
        settingsScreen;

/// Shows a screen in a language and calls inspect while it is up.
typedef _Show = Future<void> Function(
    WidgetTester tester, String lang, Future<void> Function() inspect);

_Show _plain(Widget Function() build, Size size, {String? accent}) =>
    (tester, lang, inspect) async {
      await pumpScreen(tester, build(), size: size, lang: lang, accent: accent);
      await inspect();
    };

_Show _companion(
        Future<Home> Function(WidgetTester tester,
                {Brightness brightness, String lang})
            show,
        {bool openTicket = false}) =>
    (tester, lang, inspect) async {
      final home = await show(tester, lang: lang);
      if (openTicket) {
        home.router.open('tickets/24');
        await settle(tester);
      }
      await inspect();
      await takeDown(tester);
    };

final Map<String, _Show> _screens = {
  'home': _plain(homeScreen, mainSize),
  for (final g in settingsGroups)
    'settings-$g': _plain(() => settingsScreen(g), mainSize),
  'session-toolbar': _plain(remoteToolbarScreen, mainSize),
  'cm-request': _plain(cmRequestScreen, cmSize),
  'cm-connected': _plain(cmConnectedScreen, cmSize),
  'cm-bar': _plain(cmBarScreen, cmBarSize, accent: fernAccent),
  'cm-card': _plain(cmCardScreen, cmCardSize, accent: fernAccent),
  'chat': (tester, lang, inspect) => withChat(
      tester, size: chatShotSize, lang: lang, (chat) async {
        await showConversation(tester, chat);
        await inspect();
      }),
  'companion-help': _companion(showCompanionHelp),
  'companion-messages': _companion(showCompanionMessages),
  'companion-ticket-form': _companion(showCompanionTicketForm),
  'companion-tickets': _companion(showCompanionTickets),
  'companion-ticket': _companion(showCompanionTickets, openTicket: true),
  'companion-setup': _plain(
      () => companionSetupScreen(FakeOnboardingService()), companionSetupSize),
  'companion-setup-done': (tester, lang, inspect) async {
    await pumpScreen(tester, companionSetupDoneScreen(),
        size: companionSetupSize, lang: lang, accent: fernAccent);
    await tester.pump();
    await inspect();
  },
  'companion-setup-waits': (tester, lang, inspect) async {
    await pumpScreen(tester, companionSetupDoneScreen(waits: true),
        size: companionSetupSize, lang: lang, accent: fernAccent);
    await tester.pump();
    await tester.pump();
    expect(find.byKey(const ValueKey('rcv-waits')), findsOneWidget);
    await inspect();
  },
  for (final s in ['consent', 'ended-feedback'])
    'quick-support-$s': _plain(
        () => quickSupportScreen(quickSupportStates[s]!), qsSize,
        accent: fernAccent),
  'first-start': _plain(() => firstStartScreen(FakeOnboardingService()), mainSize),
  'joining-done': _plain(joiningDoneScreen, mainSize, accent: fernAccent),
  'install': (tester, lang, inspect) async {
    final path = TextEditingController(text: r'C:\Program Files\NeoDesk');
    addTearDown(path.dispose);
    await pumpScreen(tester, installScreen('options', path),
        size: installSize, lang: lang);
    await inspect();
  },
};

/// Labels that belong on one line, by the widget they sit in.
final _oneLine = <Finder>[
  find.byWidgetPredicate((w) => w is NdTabs),
  find.byType(CmTabs),
  find.byWidgetPredicate((w) => w is NdSegmented),
  find.byWidgetPredicate((w) => w is SettingsNav),
  find.byType(NdTitleBar),
  find.byType(NdToolbarButton),
  find.byType(NdSearchField),
  find.byWidgetPredicate((w) =>
      w.key is ValueKey<String> &&
      (w.key as ValueKey<String>).value.startsWith('rcv-nav-')),
];

final _rawKey = RegExp(r'(?<![A-Za-z0-9])nd-[a-z0-9]+(?:-[a-z0-9]+)*');
final _keyShape = RegExp(r'^[a-z0-9]+(?:[-_.][a-z0-9]+)+$');
final _patterns = <String, RegExp>{};

/// Whether [text] came from translate(), with its {} filled or not.
bool _isAppText(String text) {
  final log = translationLog.texts;
  if (log.contains(text)) return true;
  for (final t in log) {
    if (!t.contains('{}')) continue;
    final re = _patterns.putIfAbsent(
        t,
        () => RegExp(
            '^${t.split('{}').map(RegExp.escape).join('.*')}\$',
            dotAll: true));
    if (re.hasMatch(text)) return true;
  }
  return false;
}

String _short(String s) => s.length > 60 ? '${s.substring(0, 57)}...' : s;

/// Where Flutter says an error comes from, as lib/... or test/....
String _where(FlutterErrorDetails d) {
  final lines = d.toString().split('\n');
  final i = lines.indexWhere((l) => l.contains('relevant error-causing widget'));
  if (i < 0 || i + 1 >= lines.length) return '';
  final l = lines[i + 1].trim();
  final m = RegExp(r'((?:lib|test)/[^ ]+:\d+)').firstMatch(l);
  return ' (${l.split(' ').first} at ${m?.group(1) ?? l})';
}

List<String> _problems(WidgetTester tester, List<FlutterErrorDetails> errors,
    String lang) {
  final out = <String>[];
  for (final d in errors) {
    out.add('${d.exceptionAsString().split('\n').first}${_where(d)}');
  }

  final shown = <String>[
    for (final w in tester.widgetList<RichText>(find.byType(RichText)))
      w.text.toPlainText(),
    for (final w in tester.widgetList<EditableText>(find.byType(EditableText)))
      w.controller.text,
    for (final w in tester.widgetList<Tooltip>(find.byType(Tooltip)))
      w.message ?? '',
    for (final w in tester.widgetList<Semantics>(find.byType(Semantics)))
      w.properties.label ?? '',
  ].where((t) => t.isNotEmpty).toSet();
  for (final t in shown) {
    for (final m in _rawKey.allMatches(t)) {
      out.add('raw key ${m.group(0)} in "${_short(t)}"');
    }
  }
  for (final k in translationLog.missing) {
    if (!k.startsWith('nd-') && _keyShape.hasMatch(k) && shown.contains(k)) {
      out.add('raw key $k: no language file has it');
    }
  }
  if (lang != 'en') {
    for (final k in translationLog.english) {
      if (k.startsWith('nd-')) out.add('$k is missing from $lang.rs');
    }
  }

  final checked = <RenderParagraph>{};
  for (final f in _oneLine) {
    for (final box in f.evaluate()) {
      final boxRect = tester.getRect(find.byElementPredicate((e) => e == box));
      for (final e in find
          .descendant(
              of: find.byElementPredicate((e) => e == box),
              matching: find.byType(RichText))
          .evaluate()) {
        final p = e.renderObject! as RenderParagraph;
        final text = p.text.toPlainText();
        if (!checked.add(p) || !_isAppText(text)) continue;
        if (p.getMaxIntrinsicWidth(double.infinity) > p.size.width + 0.5) {
          out.add('"${_short(text)}" breaks in ${box.widget.runtimeType}');
        }
        final r = tester.getRect(find.byElementPredicate((x) => x == e));
        if (r.left < boxRect.left - 0.5 || r.right > boxRect.right + 0.5) {
          out.add('"${_short(text)}" leaves its ${box.widget.runtimeType}');
        }
      }
    }
  }
  // A select shows its value on one line with an ellipsis and the whole
  // text in its menu.
  final selectValues = find
      .descendant(
          of: find.byWidgetPredicate((w) => w is NdSelect),
          matching: find.byType(RichText))
      .evaluate()
      .toSet();
  for (final e in find.byType(RichText).evaluate()) {
    if (selectValues.contains(e)) continue;
    final p = e.renderObject! as RenderParagraph;
    final text = p.text.toPlainText();
    if (!_isAppText(text)) continue;
    if (p.didExceedMaxLines ||
        p.textSize.width > p.size.width + 0.5 ||
        p.textSize.height > p.size.height + 0.5) {
      final owner = e.debugGetCreatorChain(5).split(' ← ').skip(1).join(' < ');
      out.add('"${_short(text)}" is cut in $owner');
    }
  }
  return out;
}

void main() {
  // Grouped with plain spaces, an ID read 739 205 418 in Arabic and Hebrew.
  testWidgets('an ID keeps its order in a right-to-left line', (tester) async {
    await pumpScreen(
        tester, Center(child: Text(formatNdId('418205739'))),
        size: const Size(300, 100), lang: 'ar');
    final p = tester.renderObject<RenderParagraph>(find.byType(RichText));
    expect(p.textDirection, TextDirection.rtl);
    double left(int from) => p
        .getBoxesForSelection(TextSelection(baseOffset: from, extentOffset: from + 3))
        .first
        .left;
    expect(left(0), lessThan(left(8)), reason: '418 shows right of 739');
  });

  // The mark's shapes were placed from the left and covered the texts of
  // the right-to-left first start.
  for (final lang in ['en', 'ar']) {
    testWidgets('the first start keeps its mark beside the texts ($lang)',
        (tester) async {
      useLanguage(lang);
      await pumpScreen(tester, firstStartScreen(FakeOnboardingService()),
          size: mainSize, lang: lang);
      final mark = tester.getRect(find.byWidgetPredicate(
          (w) => w is CustomPaint && w.painter is NdMarkPainter));
      for (final key in ['nd-first-start-title', 'nd-first-start-lead']) {
        final text = tester.getRect(find.text(tr(key)));
        expect(text.overlaps(mark), isFalse, reason: '$key under the mark');
      }
    });
  }

  for (final lang in checkedLanguages) {
    group(lang, () {
      for (final s in _screens.entries) {
        testWidgets('${s.key} fits', (tester) async {
          translationLog.clear();
          useLanguage(lang);
          final errors = <FlutterErrorDetails>[];
          final old = FlutterError.onError;
          FlutterError.onError = errors.add;
          addTearDown(() => FlutterError.onError = old);
          var problems = <String>[];
          await s.value(tester, lang, () async {
            FlutterError.onError = old;
            problems = _problems(tester, errors, lang);
            await shot(tester, 'fit-$lang-${s.key}', Brightness.light);
          });
          FlutterError.onError = old;
          expect(problems, isEmpty,
              reason: '${s.key} in $lang:\n${problems.join('\n')}');
        });
      }
    });
  }
}

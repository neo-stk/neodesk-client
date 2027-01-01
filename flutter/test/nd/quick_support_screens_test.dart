import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/quick_support_app.dart';
import 'package:flutter_hbb/onboarding/quick_support_view.dart';
import 'package:flutter_hbb/onboarding/session_feedback.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'fixtures.dart';
import 'harness.dart';

/// The quick support window's size.
const qsSize = Size(480, 720);

/// The branding the quick support window reads, without the client core.
class _NoBranding implements BrandingModel {
  @override
  final hasLogo = false.obs;
  @override
  final logoPath = ''.obs;
  @override
  final logoEpoch = 0.obs;
  @override
  final hasIcon = false.obs;
  @override
  final iconPath = ''.obs;
  @override
  final accentColor = ''.obs;
  @override
  bool get showsPoweredBy => false;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

const _base = OnboardingState(
  phase: OnboardingPhase.supportConsent,
  server: fernServer,
  company: fernCompany,
  supporterName: 'Mara Jensen',
  companyPhone: '+49 30 5550 1420',
  fileName: 'NeoDesk-QuickSupport-help.fernhill.example-R8TW3NPA.exe',
  link: 'neodesk://support/help.fernhill.example/R8TW3NPA',
);

Widget _window(Widget child) => NdWindowFrame(
      titleBar: NdTitleBar(
        height: 36,
        brand: NdTitleBrand(title: tr('nd-qs-window-title')),
        controls: NdWindowControls(
            onMinimize: () {}, onClose: () {}, height: 36),
      ),
      child: child,
    );

Widget _qs(OnboardingState s,
        {List<String>? calls,
        List<Map<String, Object>>? sent,
        Widget? logo}) =>
    _window(
      QuickSupportView(
        state: s,
        logo: logo ?? fernLogo(),
        poweredBy: NdPoweredBy(form: NdPoweredByForm.compact, onOpen: () {}),
        onFeedback: (answers) => sent?.add(answers),
        onAllow: (grants) => calls?.add(
            ['allow', ...grants.names].join(' ')),
        onDecline: () => calls?.add('decline'),
        onCancel: () => calls?.add('cancel'),
        onClose: () => calls?.add('close'),
        onRetry: () => calls?.add('retry'),
      ),
    );

/// A session of 14 minutes with two files and three chat lines, then the
/// console's feedback form.
final _ended = _base.copyWith(
  phase: OnboardingPhase.supportEnded,
  sessionStarted: DateTime(2026, 11, 27, 10, 0),
  sessionEnded: DateTime(2026, 11, 27, 10, 14),
  files: [
    OnboardingFileLine(
        toThisComputer: true,
        path: r'C:\Users\jo\Downloads\printer-driver.zip',
        name: 'printer-driver.zip',
        time: DateTime(2026, 11, 27, 10, 4)),
    OnboardingFileLine(
        toThisComputer: false,
        path: r'C:\Users\jo\Desktop\error.log',
        name: 'error.log',
        time: DateTime(2026, 11, 27, 10, 6)),
  ],
  messages: [
    for (var i = 0; i < 3; i++)
      OnboardingChatMessage(
          fromSupporter: i.isEven,
          text: 'line $i',
          time: DateTime(2026, 11, 27, 10, i)),
  ],
);

const _form = [
  FeedbackQuestion(
      id: 'q1',
      kind: FeedbackKind.rating,
      label: 'How happy are you with the help?',
      required: true),
  FeedbackQuestion(
      id: 'q2',
      kind: FeedbackKind.text,
      label: 'Anything you want to tell us?',
      long: true),
];

/// The quick support window's states by the name of their screenshot.
final quickSupportStates = {
  'connecting': _base.copyWith(phase: OnboardingPhase.supportConnecting),
  'connecting-failed': _base.copyWith(
      phase: OnboardingPhase.supportConnecting,
      errorKind: OnboardingError.tooManyTries,
      error: 'Too many tries. Wait a minute and try again.'),
  'consent': _base,
  'waiting': _base.copyWith(phase: OnboardingPhase.supportWaiting),
  'ended': _base.copyWith(phase: OnboardingPhase.supportEnded),
  'expired': _base.copyWith(phase: OnboardingPhase.supportExpired),
  'ended-summary': _ended,
  'ended-feedback': _ended.copyWith(feedback: _form),
  'ended-feedback-sent':
      _ended.copyWith(feedback: _form, feedbackState: FeedbackState.sent),
};

/// The quick support window in [state].
Widget quickSupportScreen(OnboardingState state) => _qs(state);

void main() {
  for (final e in quickSupportStates.entries) {
    forBothThemes('quick support ${e.key}', (tester, b) async {
      await pumpScreen(tester, _qs(e.value),
          size: qsSize, brightness: b, accent: fernAccent);
      await shot(tester, 'client-quick-support-${e.key}', b);
    });
  }

  // The hoster's square icon next to the company, in place of the logo
  forBothThemes('quick support waiting with the icon', (tester, b) async {
    await pumpScreen(
        tester,
        _qs(_base.copyWith(phase: OnboardingPhase.supportWaiting),
            logo: fernIconMark(26)),
        size: qsSize,
        brightness: b,
        accent: fernAccent);
    await settleFileImages(tester);
    expect(
        tester.getSize(find.descendant(
            of: find.byType(BrandingLogoImage), matching: find.byType(Image))),
        const Size(26, 26));
    await shot(tester, 'client-quick-support-waiting-icon', b);
  });

  // While the supporter's connection waits in the connection manager, this
  // window sends the person there instead of saying the supporter has not
  // connected (L553)
  for (final lang in ['en', 'de']) {
    testWidgets('a waiting request sends the person to the other window ($lang)',
        (tester) async {
      await pumpScreen(
          tester,
          _qs(_base.copyWith(
              phase: OnboardingPhase.supportWaiting, asking: 'Mara Jensen')),
          size: qsSize,
          lang: lang);
      expect(find.text(tr('nd-qs-asking-title', ['Mara Jensen'])), findsOneWidget);
      expect(find.text(tr('nd-qs-asking-line')), findsOneWidget);
      expect(find.text(tr('nd-qs-waiting-title', ['Mara'])), findsNothing);
      if (lang == 'de') {
        expect(find.text('Mara Jensen möchte sich verbinden'), findsOneWidget);
      }
    });
  }

  // The server refused this computer (a revoked ID, L550): the window says
  // why and what to do, in the app's words, not only "the session ended"
  testWidgets('a refused computer says why the session ended', (tester) async {
    useLanguage('de');
    const words =
        'Der Zugang dieses Computers wurde auf diesem Server widerrufen. Bitte die Person, die dir den Link geschickt hat, ihn in der Konsole zu entsperren, und öffne den Link dann noch einmal.';
    await pumpScreen(
        tester,
        _qs(_base.copyWith(
            phase: OnboardingPhase.supportEnded,
            errorKind: OnboardingError.refused,
            reason: words)),
        size: qsSize,
        lang: 'de');
    expect(find.text(tr('nd-qs-refused-title')), findsOneWidget);
    expect(find.text(words), findsOneWidget);
    expect(find.text(tr('nd-qs-ended-title')), findsNothing);
  });

  // A start that fails for another reason than no connection (too many
  // tries, a certificate that isn't valid, a server error) says so with the
  // core's sentence and offers Try again, instead of the spinner for ever
  for (final failure in {
    OnboardingError.tooManyTries: 'Too many tries. Wait a minute and try again.',
    OnboardingError.refused: "help.fernhill.example didn't accept this computer.",
    OnboardingError.other:
        "The certificate of help.fernhill.example isn't valid, so the connection isn't safe. Ask your admin.",
  }.entries) {
    testWidgets('a start that failed says why and offers Try again (${failure.key.name})',
        (tester) async {
      final calls = <String>[];
      await pumpScreen(
          tester,
          _qs(
              _base.copyWith(
                  phase: OnboardingPhase.supportConnecting,
                  errorKind: failure.key,
                  error: failure.value),
              calls: calls),
          size: qsSize);
      expect(find.text(failure.value), findsOneWidget);
      expect(find.text(tr('nd-join-failed-title')), findsOneWidget);
      expect(find.text(tr('nd-qs-connecting-title')), findsNothing);
      expect(find.byType(NdSpinner), findsNothing);
      await tester.tap(find.text(tr('nd-try-again')));
      await tester.tap(find.text(translate('Cancel')));
      expect(calls, ['retry', 'cancel']);
    });
  }

  testWidgets('a failed start without a sentence of the core still offers Try again',
      (tester) async {
    await pumpScreen(
        tester,
        _qs(_base.copyWith(
            phase: OnboardingPhase.supportConnecting,
            errorKind: OnboardingError.tooManyTries)),
        size: qsSize);
    expect(find.text(tr('nd-invite-error-too-many')), findsOneWidget);
    expect(find.text(tr('nd-try-again')), findsOneWidget);
    expect(find.byType(NdSpinner), findsNothing);
  });

  // A server that doesn't answer is not always the person's internet: the
  // server may be down. The screen said "No internet connection".
  testWidgets('a server that does not answer is named, not the internet',
      (tester) async {
    for (final lang in checkedLanguages) {
      await pumpScreen(
          tester,
          _qs(_base.copyWith(
              phase: OnboardingPhase.supportConnecting,
              errorKind: OnboardingError.unreachable)),
          size: qsSize,
          lang: lang);
      expect(find.text(langTable(lang)['nd-qs-offline-title']!), findsOneWidget,
          reason: lang);
      expect(find.text(tr('nd-qs-offline-lead', [fernCompany])), findsOneWidget,
          reason: lang);
      expect(find.text(tr('nd-try-again')), findsOneWidget, reason: lang);
    }
    await pumpScreen(
        tester,
        _qs(_base.copyWith(
            phase: OnboardingPhase.supportConnecting,
            errorKind: OnboardingError.unreachable)),
        size: qsSize);
    expect(find.text("Can't reach the server"), findsOneWidget);
    expect(find.textContaining('No internet'), findsNothing);
    expect(find.textContaining('the server may be down'), findsOneWidget);
  });

  testWidgets('a start without an error keeps the spinner', (tester) async {
    await pumpScreen(tester,
        _qs(_base.copyWith(phase: OnboardingPhase.supportConnecting)),
        size: qsSize);
    expect(find.text(tr('nd-qs-connecting-title')), findsOneWidget);
    expect(find.byType(NdSpinner), findsOneWidget);
    expect(find.text(tr('nd-try-again')), findsNothing);
  });

  // One in-session UI (Companion step 1): during the session the shared
  // connection window is the bar. The quick support window no longer turns
  // into one: it hides while the supporter is connected and comes back for
  // the end and the feedback.
  testWidgets('quick support hands the session to the connection window',
      (tester) async {
    final calls = <MethodCall>[];
    const channel = MethodChannel('window_manager');
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(channel,
        (call) async {
      calls.add(call);
      return call.method.startsWith('is') ? false : null;
    });
    addTearDown(() => tester.binding.defaultBinaryMessenger
        .setMockMethodCallHandler(channel, null));
    if (!Get.isRegistered<BrandingModel>()) {
      Get.put<BrandingModel>(_NoBranding(), permanent: true);
    }
    final service = FakeOnboardingService(
        _base.copyWith(phase: OnboardingPhase.supportWaiting), true);
    await pumpScreen(tester, QuickSupportWindow(service: service),
        size: qsSize);
    await tester.pump();
    expect(calls.map((c) => c.method), isNot(contains('hide')));

    calls.clear();
    service.emit(_base.copyWith(phase: OnboardingPhase.supportInSession));
    await tester.pump();
    await tester.pump();
    final methods = calls.map((c) => c.method).toList();
    expect(methods, contains('hide'));
    // Not the bar any more: the window keeps its size and stays out of
    // always-on-top
    expect(methods, isNot(contains('setBounds')));
    expect(methods, isNot(contains('setAlwaysOnTop')));
    expect(methods, isNot(contains('setSkipTaskbar')));

    calls.clear();
    service.emit(_ended.copyWith(feedback: _form));
    await tester.pump();
    await tester.pump();
    expect(calls.map((c) => c.method),
        containsAllInOrder(['show', 'focus']));
    expect(find.text(tr('nd-qs-ended-title')), findsOneWidget);
    expect(find.text(tr('nd-qs-feedback-title')), findsOneWidget);
  });

  testWidgets('consent lists exactly what is given; text and files only when ticked',
      (tester) async {
    final calls = <String>[];
    await pumpScreen(tester, _qs(_base, calls: calls), size: qsSize);
    expect(find.text('See your screen'), findsOneWidget);
    expect(find.text('Use your mouse and keyboard'), findsOneWidget);
    expect(find.text('Only if you tick it, Mara can also:'), findsOneWidget);
    // Nothing ticked: Allow gives the screen, the mouse and the keyboard.
    await tester.tap(find.text('Allow'));
    await tester.tap(find.text('Copy text between the two computers'));
    await tester.pump();
    await tester.tap(find.text('Allow'));
    await tester.tap(find.text('Send and receive files'));
    await tester.pump();
    await tester.tap(find.text('Allow'));
    await tester.tap(find.text('Copy text between the two computers'));
    await tester.pump();
    await tester.tap(find.text('Allow'));
    expect(calls, [
      'allow',
      'allow clipboard',
      'allow clipboard file_transfer',
      'allow file_transfer',
    ]);
  });

  testWidgets('Allow and Decline reach the service',
      (tester) async {
    final calls = <String>[];
    await pumpScreen(tester, _qs(_base, calls: calls), size: qsSize);
    await tester.tap(find.text('Allow'));
    await tester.tap(find.text('Decline'));
    expect(calls, ['allow', 'decline']);
  });

  testWidgets('consent names the supporter and company, and without a company only the supporter',
      (tester) async {
    await pumpScreen(tester, _qs(_base), size: qsSize);
    expect(
        find.text(
            'Mara Jensen from Fernhill IT wants to see your screen to help you'),
        findsOneWidget);
    expect(find.text('If you allow it, Mara can:'), findsOneWidget);
    await pumpScreen(
        tester,
        _qs(const OnboardingState(
            phase: OnboardingPhase.supportConsent,
            supporterName: 'Mara Jensen')),
        size: qsSize);
    expect(find.text('Mara Jensen wants to see your screen to help you'),
        findsOneWidget);
  });

  // The lock next to the server says the link is HTTPS. A console on
  // plain HTTP showed it too.
  testWidgets('the server gets the lock only for a link over HTTPS',
      (tester) async {
    Finder lock() => find.byIcon(NdIcons.lock);
    await pumpScreen(tester, _qs(_base), size: qsSize);
    expect(find.text(fernServer), findsOneWidget);
    expect(lock(), findsOneWidget);
    for (final link in [
      'neodesk://support/192.168.1.5:5000/R8TW3NPA?http=1',
      'http://192.168.1.5:5000/s/R8TW3NPA',
    ]) {
      await pumpScreen(
          tester,
          _qs(_base.copyWith(server: '192.168.1.5:5000', link: link)),
          size: qsSize);
      expect(find.text('192.168.1.5:5000'), findsOneWidget, reason: link);
      expect(lock(), findsNothing, reason: link);
    }
    await pumpScreen(
        tester,
        _qs(_base.copyWith(
            link: 'https://help.fernhill.example/s/R8TW3NPA')),
        size: qsSize);
    expect(lock(), findsOneWidget);
  });

  testWidgets('the end shows who helped, how long, and the files and messages',
      (tester) async {
    await pumpScreen(tester, _qs(_ended), size: qsSize);
    expect(find.text(tr('nd-qs-ended-title')), findsOneWidget);
    expect(find.text(tr('nd-qs-summary-helper')), findsOneWidget);
    expect(find.text('Mara Jensen'), findsOneWidget);
    expect(find.text('14 min'), findsOneWidget);
    expect(find.text(tr('nd-qs-summary-files')), findsOneWidget);
    expect(find.text(tr('nd-qs-summary-messages')), findsOneWidget);
    // No form from the console: Close only
    expect(find.text(tr('nd-qs-feedback-send')), findsNothing);
    expect(find.text('Close'), findsOneWidget);
  });

  testWidgets('a session without files or chat leaves those rows out',
      (tester) async {
    await pumpScreen(
        tester,
        _qs(_ended.copyWith(files: const [], messages: const [])),
        size: qsSize);
    expect(find.text(tr('nd-qs-summary-length')), findsOneWidget);
    expect(find.text(tr('nd-qs-summary-files')), findsNothing);
    expect(find.text(tr('nd-qs-summary-messages')), findsNothing);
  });

  testWidgets('Send waits for the required stars and sends what was given',
      (tester) async {
    final sent = <Map<String, Object>>[];
    await pumpScreen(tester, _qs(_ended.copyWith(feedback: _form), sent: sent),
        size: qsSize);
    expect(find.text('How happy are you with the help?'), findsOneWidget);
    final send = find.text(tr('nd-qs-feedback-send'));
    expect(send, findsOneWidget);

    // The comment alone is not enough: the stars are required
    await tester.enterText(find.byType(TextField), 'Quick and friendly');
    await tester.pump();
    await tester.ensureVisible(send);
    await tester.pumpAndSettle();
    await tester.tap(send);
    await tester.pump();
    expect(sent, isEmpty);

    final four = find.byTooltip(tr('nd-qs-stars', [4]));
    await tester.ensureVisible(four);
    await tester.pumpAndSettle();
    await tester.tap(four);
    await tester.pump();
    await tester.ensureVisible(send);
    await tester.pumpAndSettle();
    await tester.tap(send);
    await tester.pump();
    expect(sent, [
      {'q1': 4, 'q2': 'Quick and friendly'}
    ]);
  });

  testWidgets('after Send the form gives way to thanks', (tester) async {
    await pumpScreen(
        tester,
        _qs(_ended.copyWith(
            feedback: _form, feedbackState: FeedbackState.sent)),
        size: qsSize);
    expect(find.text(tr('nd-qs-feedback-thanks')), findsOneWidget);
    expect(find.text('How happy are you with the help?'), findsNothing);
    expect(find.text(tr('nd-qs-feedback-send')), findsNothing);
  });

  testWidgets('a failed Send says so and keeps the form', (tester) async {
    await pumpScreen(
        tester,
        _qs(_ended.copyWith(
            feedback: _form, feedbackState: FeedbackState.failed)),
        size: qsSize);
    expect(find.text(tr('nd-qs-feedback-failed')), findsOneWidget);
    expect(find.text('How happy are you with the help?'), findsOneWidget);
  });

  // Every question of the feedback form can be reached in the fixed
  // window without knowing to scroll: it is in view, or "More below" shows
  // at the foot of the screen and brings it into view. At the normal text
  // size the questions come before the summary and fit (#576).
  for (final lang in ['en', 'de', 'fi']) {
    for (final scale in [1.0, 1.5, 2.0]) {
      testWidgets('every feedback question reachable ($lang, ${scale}x text)',
          (tester) async {
        await pumpScreen(
            tester,
            Builder(
                builder: (context) => MediaQuery(
                    data: MediaQuery.of(context)
                        .copyWith(textScaler: TextScaler.linear(scale)),
                    child: _qs(_ended.copyWith(feedback: _form)))),
            size: qsSize,
            lang: lang);
        final area = find
            .ancestor(
                of: find.byType(FeedbackStars), matching: find.byType(Scrollable))
            .first;
        final cue = find.byKey(const ValueKey('qs-more-below'));
        // The part of the screen the person sees: the scroll area above the
        // cue, when it shows
        Rect seen() {
          final v = tester.getRect(area);
          if (cue.evaluate().isEmpty) return v;
          return Rect.fromLTRB(v.left, v.top, v.right, tester.getRect(cue).top);
        }

        bool inView(Finder f) {
          final r = tester.getRect(f);
          final v = seen();
          return r.top >= v.top - 0.5 && r.bottom <= v.bottom + 0.5;
        }

        if (lang == 'en' && scale == 1.5) {
          await shot(tester, 'client-quick-support-feedback-large-text',
              Brightness.light);
        }
        var presses = 0;
        for (final (name, question) in [
          ('the rating', find.byType(FeedbackStars)),
          ('the text question', find.byType(NdField)),
        ]) {
          while (!inView(question)) {
            expect(cue, findsOneWidget,
                reason: '$name is out of view and nothing shows there is more');
            expect(presses, lessThan(10), reason: '$name never comes into view');
            await tester.tap(find.descendant(
                of: cue, matching: find.text(tr('nd-qs-more-below'))));
            await tester.pumpAndSettle();
            presses++;
          }
        }
        if (lang == 'en' && scale == 1.0) {
          expect(presses, 0, reason: 'the form fits at the normal text size');
        }
        // At the end nothing is left below, so the cue is gone
        while (cue.evaluate().isNotEmpty && presses < 20) {
          await tester.tap(find.descendant(
              of: cue, matching: find.text(tr('nd-qs-more-below'))));
          await tester.pumpAndSettle();
          presses++;
        }
        expect(cue, findsNothing);
        expect(find.text(tr('nd-qs-feedback-send')).hitTestable(), findsOneWidget);
      });
    }
  }

  test('a session length reads as people say it', () {
    useLanguage('en');
    expect(sessionLengthText(const Duration(seconds: 40)), 'Under a minute');
    expect(sessionLengthText(const Duration(minutes: 14, seconds: 50)),
        '14 min');
    expect(sessionLengthText(const Duration(hours: 1, minutes: 5)),
        '1 hr 5 min');
  });
}

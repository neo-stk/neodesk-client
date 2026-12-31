// The connection window as the one in-session UI (Companion step 1): the bar
// at the top of the screen during a session, the card with the switches
// when the person expands it, and the people it names (A271).
//
// The window's page (server_page.dart ConnectionManager) needs the client
// core, so these tests build the bar and the card from the same parts the
// page uses: CmBarOrCard switches between them, cmBarPeople and cmBarText
// name the people, cmBarAllowed and cmBarClient pick the shape and the
// connection.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart' show translate;
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_hbb/desktop/pages/server_page.dart'
    show
        CmFileList,
        CmWindowShaper,
        cmActive,
        cmBarActivity,
        cmBarAllowed,
        cmBarClient,
        cmBarOrganization,
        cmBarPeople,
        cmBarRingingCall,
        cmBarVoiceCallText,
        cmTabLabel;
import 'package:flutter_hbb/models/cm_file_model.dart';
import 'package:flutter_hbb/models/file_model.dart' show JobState;
import 'package:flutter_hbb/models/server_model.dart'
    show Client, cmTakeUpdate;
import 'package:flutter_test/flutter_test.dart';

import '../a11y/a11y_helpers.dart' show recordAnnouncements;
import 'fixtures.dart' show fernAccent;
import 'harness.dart';

/// The bar's and the card's window sizes.
const cmBarSize = Size(760, 64);
const _barPanelSize = Size(760, 472);
const cmCardSize = Size(380, 600);

/// Room for the bar and the card, as the window is either.
const _windowSize = Size(760, 600);

/// A caller as the connection manager gets it.
Client _client(int id, String name, String peerId,
    {bool authorized = true,
    bool vouched = false,
    String namedVia = '',
    String? company,
    bool file = false,
    bool disconnected = false,
    bool incomingVoiceCall = false}) {
  final c = Client(id, authorized, file, false, name, peerId, true, true, true);
  c.vouched = vouched;
  c.namedVia = namedVia;
  c.company = company;
  c.disconnected = disconnected;
  c.incomingVoiceCall = incomingVoiceCall;
  return c;
}

/// A browser session of the web console that came in with the device
/// password the console stored, whose caller the server named afterwards
/// (#673).
final _olga = _client(1, 'Olga Operator', 'neodesk-web-k2j4h8',
    namedVia: 'console');

/// The quick support supporter the server named (the redeem answer or a
/// vouched click).
final _mara = _client(1, 'Mara Jensen', 'neodesk-web-mwwuezpy', vouched: true);

List<CmPermission> _perms() => [
      CmPermission(
          label: tr('nd-cm-perm-input'), value: true, onChanged: (_) {}),
      CmPermission(
          label: tr('nd-cm-perm-clipboard'), value: false, onChanged: (_) {}),
      CmPermission(
          label: tr('nd-cm-perm-files'), value: false, onChanged: (_) {}),
      CmPermission(
          label: tr('nd-cm-perm-sound'), value: true, onChanged: (_) {}),
    ];

/// The bar as the page builds it for [clients].
Widget _bar(List<Client> clients, VoidCallback expand,
    {bool quickSupport = true,
    List<String>? calls,
    Widget? panel,
    bool files = false}) {
  final people = cmBarPeople(clients, quickSupport: quickSupport);
  // As server_page.dart's bar: a ringing voice call surfaces Accept and
  // Dismiss on the folded bar
  final ringing = cmBarRingingCall(clients);
  return CmBarWindow(
    bar: CmSessionBar(
      text: ringing != null
          ? cmBarVoiceCallText(
              cmBarPeople([ringing], quickSupport: quickSupport))
          : cmBarText(people,
              recorded: clients.any((c) => cmActive(c) && c.recorded)),
      onChat: () => calls?.add('chat'),
      onFiles: files ? () => calls?.add('files') : null,
      filesLabel: files ? tr('nd-qs-files-count', [2]) : null,
      filesOpen: panel != null,
      onStop: () => calls?.add('stop'),
      onExpand: expand,
      onAcceptCall: ringing == null ? null : () => calls?.add('accept'),
      onDismissCall: ringing == null ? null : () => calls?.add('dismiss'),
    ),
    panel: panel,
  );
}

/// The card: one tab label per person, then the selected one's header, its
/// tabs and the switches, and the control that collapses it.
Widget _card(List<Client> clients, VoidCallback? collapse,
        {bool quickSupport = true, String? note}) =>
    Builder(builder: (context) {
      final people = cmBarPeople(clients, quickSupport: quickSupport);
      return NdWindowFrame(
        titleBar: NdTitleBar(
          brand: NdTitleBrand(
              title: cmWindowTitle('NeoDesk', quickSupport: quickSupport)),
          controls: Row(mainAxisSize: MainAxisSize.min, children: [
            if (collapse != null)
              NdIconButton(
                  icon: NdIcons.expandLess,
                  tooltip: tr('nd-cm-bar-collapse'),
                  onPressed: collapse),
            NdWindowControls(onMinimize: () {}),
          ]),
        ),
        child: CmScreen(
          onReportAbuse: () {},
          body: Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
            if (people.length > 1)
              Padding(
                padding: const EdgeInsets.fromLTRB(20, 12, 20, 0),
                child: Row(children: [
                  for (final p in people)
                    Padding(
                        padding: const EdgeInsets.only(right: 16),
                        child: Text(p, key: ValueKey('tab-$p'))),
                ]),
              ),
            Padding(
              padding: const EdgeInsets.fromLTRB(20, 20, 20, 0),
              child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    CmHeader(
                        name: people.isEmpty ? 'Mara Jensen' : people.first,
                        subtitle: cmConnectedFor(const Duration(minutes: 4)),
                        note: note),
                    // As server_page.dart's card
                    if (clients.any((c) => c.recorded && !c.disconnected)) ...[
                      const SizedBox(height: 16),
                      const CmRecordedNotice(),
                    ],
                    const SizedBox(height: 16),
                    CmTabs(value: CmTab.access, onChanged: (_) {}),
                  ]),
            ),
            Expanded(
              child: CmTabBody(
                tab: CmTab.access,
                access: _perms(),
                chat: (_) => const SizedBox(),
                files: (_) => const SizedBox(),
              ),
            ),
          ]),
          foot: NdButton(
              label: tr('nd-cm-stop'),
              kind: NdButtonKind.danger,
              size: NdButtonSize.lg,
              block: true,
              onPressed: () {}),
        ),
      );
    });

/// The window that switches between them, as the page uses it.
Widget _window(List<Client> clients,
        {List<CmShape>? shapes, bool quickSupport = true}) =>
    CmBarOrCard(
      barAllowed: cmBarAllowed(clients),
      onShape: shapes?.add,
      bar: (expand) => _bar(clients, expand, quickSupport: quickSupport),
      card: (collapse) =>
          _card(clients, collapse, quickSupport: quickSupport),
    );

List<CmFileLog> _jobs() => [
      CmFileLog()
        ..id = 1
        ..fileName = r'C:\Users\jo\Downloads\printer-driver.zip'
        ..action = CmFileAction.remoteToLocal
        ..totalSize = 4718592
        ..finishedSize = 4718592
        ..state = JobState.done,
      CmFileLog()
        ..id = 2
        ..fileName = r'C:\Users\jo\Desktop\error.log'
        ..action = CmFileAction.localToRemote
        ..totalSize = 1536
        ..finishedSize = 1536
        ..state = JobState.done,
    ];

/// The bar of a quick support session with Mara, with the files button.
Widget cmBarScreen() => _bar([_mara], () {}, files: true);

/// The card the bar expands into.
Widget cmCardScreen() => _card([_mara], () {});

void main() {
  final viewing = 'Mara Jensen is viewing and controlling your computer';

  testWidgets('a session collapses into the bar; expand shows the switches, '
      'collapse goes back', (tester) async {
    useLanguage('en');
    final shapes = <CmShape>[];
    await pumpScreen(tester, _window([_mara], shapes: shapes),
        size: _windowSize);
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsOneWidget);
    expect(find.text(tr('nd-cm-perm-input')), findsNothing);
    expect(shapes.last, CmShape.bar);

    await tester.tap(find.byTooltip(tr('nd-cm-bar-expand')));
    await tester.pump();
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsNothing);
    expect(find.text(tr('nd-cm-tab-access')), findsOneWidget);
    expect(find.byType(NdSwitch), findsNWidgets(4));
    expect(find.text(tr('nd-cm-perm-input')), findsOneWidget);
    expect(shapes.last, CmShape.card);

    await tester.tap(find.byTooltip(tr('nd-cm-bar-collapse')));
    await tester.pump();
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsOneWidget);
    expect(find.text(tr('nd-cm-perm-input')), findsNothing);
    expect(shapes.last, CmShape.bar);
  });

  testWidgets('before Allow the window stays the card, without a bar to '
      'collapse into', (tester) async {
    useLanguage('en');
    final asking = _client(1, 'Mara Jensen', 'neodesk-web-mwwuezpy',
        authorized: false, vouched: true);
    final shapes = <CmShape>[];
    await pumpScreen(tester, _window([asking], shapes: shapes),
        size: _windowSize);
    await tester.pump();
    expect(shapes.last, CmShape.card);
    expect(find.text(viewing, findRichText: true), findsNothing);
    expect(find.byTooltip(tr('nd-cm-bar-collapse')), findsNothing);
    // A second person asking while a session runs shows the card too
    expect(cmBarAllowed([_mara, _client(2, 'Jo', '828416401', authorized: false)]),
        isFalse);
    expect(cmBarAllowed([_mara]), isTrue);
    expect(cmBarAllowed([_client(1, 'Mara', '1', disconnected: true)]), isFalse);
  });

  testWidgets('after a request is allowed the window is the bar again, '
      'even when it was expanded before', (tester) async {
    useLanguage('en');
    final allowed = ValueNotifier(true);
    await pumpScreen(
        tester,
        ValueListenableBuilder<bool>(
          valueListenable: allowed,
          builder: (_, a, __) => CmBarOrCard(
            barAllowed: a,
            bar: (expand) => _bar([_mara], expand),
            card: (collapse) => _card([_mara], collapse),
          ),
        ),
        size: _windowSize);
    await tester.tap(find.byTooltip(tr('nd-cm-bar-expand')));
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsNothing);
    // A second person asks: the card with Allow and Decline
    allowed.value = false;
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsNothing);
    // Allowed: the bar
    allowed.value = true;
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsOneWidget);
  });

  testWidgets('without administrator rights the card opens and says it, and '
      'collapses again', (tester) async {
    useLanguage('en');
    final failures = ValueNotifier(0);
    await pumpScreen(
        tester,
        ValueListenableBuilder<int>(
          valueListenable: failures,
          builder: (_, n, __) => CmBarOrCard(
            barAllowed: true,
            news: n,
            bar: (expand) => _bar([_mara], expand),
            card: (collapse) => Column(children: [
              Expanded(child: _card([_mara], collapse)),
              if (n > 0) const CmElevationFailed(),
            ]),
          ),
        ),
        size: _windowSize);
    expect(find.text(viewing, findRichText: true), findsOneWidget);
    failures.value = 1;
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsNothing);
    expect(
        find.text("Couldn't get administrator rights. Try again, and choose "
            'Yes when Windows asks.'),
        findsOneWidget);
    await tester.tap(find.byTooltip(tr('nd-cm-bar-collapse')));
    await tester.pump();
    expect(find.text(viewing, findRichText: true), findsOneWidget);
  });

  testWidgets('several people: the bar counts them, expanding shows a tab each',
      (tester) async {
    useLanguage('en');
    final two = [
      _mara,
      // The same supporter's file transfer is one more connection, not one
      // more person
      _client(2, 'Mara Jensen', 'neodesk-web-mwwuezpy',
          vouched: true, file: true),
      _client(3, 'Jo Berg', '828416401', vouched: true),
    ];
    await pumpScreen(tester, _window(two), size: _windowSize);
    expect(find.text('2 people are connected'), findsOneWidget);
    await tester.tap(find.byTooltip(tr('nd-cm-bar-expand')));
    await tester.pump();
    expect(find.byKey(const ValueKey('tab-Mara Jensen')), findsOneWidget);
    expect(find.byKey(const ValueKey('tab-Jo Berg')), findsOneWidget);
    expect(cmBarPeople([two[0], two[1]], quickSupport: true), ['Mara Jensen']);
    useLanguage('de');
    expect(cmBarText(['a', 'b']).sentence,
        '2 Personen sind verbunden');
    useLanguage('en');
  });

  // A271: a name the server confirmed always wins; the caller's own name
  // counts only where the window shows it anyway
  test('the bar names people as the request names them', () {
    useLanguage('en');
    // Quick support: the confirmed supporter by name, anyone else unknown,
    // whatever name they send
    expect(cmBarPeople([_mara], quickSupport: true), ['Mara Jensen']);
    final claims = _client(1, 'Mara Jensen', 'neodesk-web-mwwuezpy');
    expect(cmBarPeople([claims], quickSupport: true), ['Someone unknown']);
    final desktop = _client(2, 'Mara Jensen', '828416401');
    expect(cmBarPeople([desktop], quickSupport: true), ['Someone unknown']);
    // The full client: a desktop caller keeps its name, the web console's
    // viewer needs the server's word
    expect(cmBarPeople([desktop], quickSupport: false), ['Mara Jensen']);
    // A managed computer passes on no name the server didn't confirm (#1184)
    expect(cmBarPeople([_client(3, '', '828416401')], quickSupport: false),
        ['Someone unknown']);
    expect(cmBarPeople([claims], quickSupport: false), ['Someone unknown']);
    expect(cmBarPeople([_mara], quickSupport: false), ['Mara Jensen']);
    // Ended connections are not on the computer any more
    expect(
        cmBarPeople([_client(4, 'Jo', '1', disconnected: true)],
            quickSupport: false),
        isEmpty);
  });

  test('a tab names the caller as the request does: unknown unless confirmed (A271)',
      () {
    useLanguage('en');
    final refused = _client(3, 'admin', 'neodesk-web-k2j4h8', authorized: false);
    expect(cmTabLabel(refused, quickSupport: false), 'Someone unknown');
    expect(cmTabLabel(refused, quickSupport: true), 'Someone unknown');
    final confirmed = _client(4, 'Olga Operator', 'neodesk-web-k2j4h8', vouched: true);
    expect(cmTabLabel(confirmed, quickSupport: false), 'Olga Operator');
    // A desktop caller outside quick support keeps its name, as on the card
    final desktop = _client(5, 'Mara', '828416401', authorized: false);
    expect(cmTabLabel(desktop, quickSupport: false), 'Mara');
  });

  test('once connected the header says who confirmed the caller (A279)', () {
    useLanguage('en');
    CmCaller of(String via, {bool vouched = true}) => cmCaller(
        name: 'Olga Operator',
        peerId: 'neodesk-web-k2j4h8',
        vouched: vouched,
        vouchedVia: via,
        quickSupport: false,
        offersAllow: false);
    expect(cmConfirmedLine(of('console'), vouched: true),
        'From the NeoDesk web console');
    expect(cmConfirmedLine(of('desktop'), vouched: true), 'From NeoDesk Desktop');
    expect(cmConfirmedLine(of('', vouched: false), vouched: false), isNull);
  });

  testWidgets('the connected header shows the confirmed line', (tester) async {
    await pumpScreen(
        tester,
        const CmHeader(
            name: 'Olga Operator',
            subtitle: 'Connected for 1 min',
            note: 'From NeoDesk Desktop'),
        size: const Size(380, 120));
    expect(find.text('Connected for 1 min'), findsOneWidget);
    expect(find.text('From NeoDesk Desktop'), findsOneWidget);
  });

  test('the bar shapes the window only after the window\'s start sized it',
      () async {
    final started = Completer<void>();
    final applied = <CmShape>[];
    final shaper = CmWindowShaper((shape, _, __) async => applied.add(shape),
        started: started.future);
    // A session let in without Allow asks for the bar before the start
    // sized the window as the card
    final asked = shaper.shape(CmShape.bar);
    await Future<void>.delayed(Duration.zero);
    expect(applied, isEmpty);
    started.complete();
    await asked;
    expect(applied, [CmShape.bar]);
    await shaper.shape(CmShape.bar);
    expect(applied, [CmShape.bar], reason: 'the same shape is set once');
    shaper.forget();
    await shaper.shape(CmShape.bar);
    expect(applied, [CmShape.bar, CmShape.bar]);
  });

  test('a change of branding widens the bar window again', () async {
    final started = Completer<void>()..complete();
    final applied = <(CmShape, bool)>[];
    final shaper = CmWindowShaper(
        (shape, _, wide) async => applied.add((shape, wide)),
        started: started.future);
    await shaper.shape(CmShape.bar);
    await shaper.shape(CmShape.bar, wide: true);
    await shaper.shape(CmShape.bar, wide: true);
    await shaper.shape(CmShape.bar);
    expect(applied, [
      (CmShape.bar, false),
      (CmShape.bar, true),
      (CmShape.bar, false),
    ]);
  });

  test('Chat and Files belong to the selected remote session', () {
    final file = _client(2, 'Mara Jensen', 'neodesk-web-mwwuezpy',
        vouched: true, file: true);
    expect(cmBarClient([file, _mara], 0)?.id, 1);
    expect(cmBarClient([file, _mara], 1)?.id, 1);
    expect(cmBarClient([file], 0)?.id, 2);
    expect(cmBarClient([_client(1, 'a', '1', authorized: false)], 0), isNull);
  });

  testWidgets('the bar keeps one sentence for one person', (tester) async {
    useLanguage('en');
    await pumpScreen(tester, _bar([_mara], () {}), size: cmBarSize);
    expect(
        find.text('Mara Jensen is viewing and controlling your computer',
            findRichText: true),
        findsOneWidget);
    useLanguage('de');
    expect(cmBarText(['Mara']).sentence, 'Mara sieht und steuert deinen Computer');
    useLanguage('en');
  });

  // A voice call ringing on the controlled side can only be answered from
  // the card today: folded, the bar shows no call controls and the person
  // can miss it. Folded + ringing must offer Accept and Dismiss, the same
  // accept and decline the card does.
  testWidgets('a ringing voice call shows Accept and Dismiss on the folded bar',
      (tester) async {
    useLanguage('en');
    final calls = <String>[];
    final ringing = _client(1, 'Mara Jensen', 'neodesk-web-mwwuezpy',
        vouched: true, incomingVoiceCall: true);
    await pumpScreen(tester, _bar([ringing], () {}, calls: calls),
        size: cmBarSize);
    await tester.pump();
    expect(cmBarRingingCall([ringing])?.id, 1);
    // The bar names the caller and the call, not the viewing session, so
    // Accept can't be taken for allowing control, and who is connected stays
    // visible while it rings. The name is bold as in the viewing sentence.
    expect(find.text('Mara Jensen: Voice call', findRichText: true),
        findsOneWidget);
    expect(find.text(viewing, findRichText: true), findsNothing);
    final text = cmBarVoiceCallText(['Mara Jensen']);
    expect(text.sentence, 'Mara Jensen: Voice call');
    expect(text.name, 'Mara Jensen', reason: 'the name is the bold part');
    // No name the rules let the bar show: "Voice call" alone, no prefix
    expect(cmBarVoiceCallText([]).sentence, 'Voice call');
    expect(cmBarVoiceCallText([]).name, '');
    expect(find.text(translate('Accept')), findsOneWidget);
    expect(find.text(translate('Dismiss')), findsOneWidget);
    // The Accept button says what accepting does
    expect(
        find.byTooltip(translate('android_new_voice_call_tip')), findsOneWidget);
    await tester.tap(find.text(translate('Accept')));
    await tester.tap(find.text(translate('Dismiss')));
    expect(calls, ['accept', 'dismiss']);

    // No call ringing: the folded bar keeps the viewing sentence, no call
    // controls
    await pumpScreen(tester, _bar([_mara], () {}), size: cmBarSize);
    await tester.pump();
    expect(cmBarRingingCall([_mara]), isNull);
    expect(find.text(viewing, findRichText: true), findsOneWidget);
    expect(find.textContaining('Voice call', findRichText: true), findsNothing);
    expect(find.text(translate('Accept')), findsNothing);
    expect(find.text(translate('Dismiss')), findsNothing);
  });

  // The bar said "is viewing and controlling your computer" for any
  // session, also a file transfer, a terminal or a tunnel alone, and with
  // keyboard and mouse turned off
  test('the bar says what the one person does on this computer', () {
    useLanguage('en');
    String say(List<Client> clients) =>
        cmBarText(['Mara'], activity: cmBarActivity(clients)).sentence;
    final screen = _client(1, 'Mara', '828416401');
    final viewOnly = _client(1, 'Mara', '828416401')..keyboard = false;
    final files = _client(2, 'Mara', '828416401', file: true);
    final terminal = _client(3, 'Mara', '828416401')..isTerminal = true;
    final camera = Client(4, true, false, true, 'Mara', '828416401', true, true, true);
    final tunnel = _client(5, 'Mara', '828416401')..portForward = '22:localhost:22';
    expect(say([screen]), 'Mara is viewing and controlling your computer');
    expect(say([viewOnly]), 'Mara is viewing your screen');
    expect(say([files]), 'Mara is accessing your files');
    expect(say([terminal]), 'Mara is using a terminal on your computer');
    expect(say([camera]), 'Mara is viewing your camera');
    expect(say([tunnel]), 'Mara is connected to your computer through a TCP tunnel');
    // The screen and the files of one person: the screen says it
    expect(say([files, screen]), 'Mara is viewing and controlling your computer');
    expect(say([files, viewOnly]), 'Mara is viewing your screen');
    // A connection that ended or waits for Allow says nothing
    final ended = _client(1, 'Mara', '828416401', disconnected: true);
    expect(say([ended, files]), 'Mara is accessing your files');
    final asking = _client(1, 'Mara', '828416401', authorized: false);
    expect(say([asking, terminal]), 'Mara is using a terminal on your computer');
    useLanguage('de');
    expect(say([viewOnly]), 'Mara sieht deinen Bildschirm');
    expect(say([files]), 'Mara greift auf deine Dateien zu');
    useLanguage('en');
  });

  test('a recorded session says so after who is connected', () {
    useLanguage('en');
    expect(cmBarText(['Mara'], recorded: true).sentence,
        'Mara is viewing and controlling your computer. This session is recorded.');
    expect(cmBarText(['a', 'b'], recorded: true).sentence,
        '2 people are connected. This session is recorded.');
    expect(cmBarText(['Mara']).sentence,
        'Mara is viewing and controlling your computer');
    useLanguage('de');
    expect(cmBarText(['Mara'], recorded: true).sentence,
        'Mara sieht und steuert deinen Computer. Diese Sitzung wird aufgezeichnet.');
    useLanguage('en');
  });

  test('a connection sent again carries whether it is recorded (#662)', () {
    // The caller starts recording after the session began: the connection
    // manager sends the authorized connection again with recorded set
    final shown = _client(1, 'Mara', '828416401');
    final update = Client.fromJson(shown.toJson()..['recorded'] = true);
    cmTakeUpdate(shown, update);
    expect(shown.recorded, isTrue);
    expect(cmBarText(['Mara'], recorded: shown.recorded).sentence,
        endsWith('This session is recorded.'));
    // Stop recording takes the note away again
    cmTakeUpdate(shown, Client.fromJson(shown.toJson()..['recorded'] = false));
    expect(shown.recorded, isFalse);
  });

  testWidgets('the card says the session is recorded', (tester) async {
    await pumpScreen(tester, const CmRecordedNotice(),
        size: cmCardSize, lang: 'de');
    expect(find.text('Diese Sitzung wird aufgezeichnet.'), findsOneWidget);
    useLanguage('en');
  });

  testWidgets('the bar is said when it appears and its controls are reached '
      'by Tab with their names', (tester) async {
    useLanguage('en');
    final said = recordAnnouncements(tester);
    final calls = <String>[];
    var expanded = 0;
    await pumpScreen(
        tester, _bar([_mara], () => expanded++, calls: calls, files: true),
        size: cmBarSize);
    await tester.pump();
    expect(said.map((a) => a.message), contains(viewing));
    expect(said.firstWhere((a) => a.message == viewing).assertive, isTrue);
    final reached = <String>[];
    for (var i = 0; i < 6; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      final focus = FocusManager.instance.primaryFocus?.context;
      final label = focus == null
          ? null
          : (focus.findAncestorWidgetOfExactType<NdButton>()?.label ??
              focus.findAncestorWidgetOfExactType<NdIconButton>()?.tooltip);
      if (label != null && !reached.contains(label)) reached.add(label);
    }
    expect(reached, [
      tr('nd-qs-files-count', [2]),
      translate('Chat'),
      tr('nd-stop'),
      tr('nd-cm-bar-expand'),
    ]);
    await tester.tap(find.text(tr('nd-stop')));
    await tester.tap(find.text(translate('Chat')));
    expect(calls, ['stop', 'chat']);
    // Each control has its name for the screen reader
    final semantics = tester.ensureSemantics();
    for (final name in reached) {
      expect(find.bySemanticsLabel(name), findsOneWidget, reason: name);
    }
    semantics.dispose();
  });

  forBothThemes('connection bar', (tester, b) async {
    await pumpScreen(tester, cmBarScreen(),
        size: cmBarSize, brightness: b, accent: fernAccent);
    await shot(tester, 'client-cm-bar', b);
  });

  forBothThemes('connection bar with files', (tester, b) async {
    await pumpScreen(
        tester,
        _bar([_mara], () {},
            files: true,
            panel: CmBarPanel(
              title: tr('nd-qs-files'),
              onClose: () {},
              child: CmFileList(jobs: _jobs()),
            )),
        size: _barPanelSize,
        brightness: b,
        accent: fernAccent);
    expect(find.text(r'C:\Users\jo\Desktop\error.log'), findsOneWidget);
    // Newest first
    expect(
        tester.getTopLeft(find.text(r'C:\Users\jo\Desktop\error.log')).dy <
            tester
                .getTopLeft(find.text(r'C:\Users\jo\Downloads\printer-driver.zip'))
                .dy,
        isTrue);
    await shot(tester, 'client-cm-bar-files', b);
  });

  forBothThemes('connection bar expanded', (tester, b) async {
    await pumpScreen(tester, cmCardScreen(),
        size: cmCardSize, brightness: b, accent: fernAccent);
    await shot(tester, 'client-cm-bar-expanded', b);
  });

  forBothThemes('a recorded session, bar and card', (tester, b) async {
    final recorded = _client(1, 'Mara Jensen', 'neodesk-web-mwwuezpy',
        vouched: true)
      ..recorded = true;
    // The note takes the wide bar, so the sentence fits
    expect(cmBarWide(CmBrand.none, recorded: true), isTrue);
    expect(cmBarWide(CmBrand.none), isFalse);
    await pumpScreen(tester, _bar([recorded], () {}),
        size: kCmBarWindowWide, brightness: b, accent: fernAccent);
    expect(find.textContaining('This session is recorded.', findRichText: true),
        findsOneWidget);
    await shot(tester, 'client-cm-bar-recorded', b);
    await pumpScreen(tester, _card([recorded], () {}),
        size: cmCardSize, brightness: b, accent: fernAccent);
    expect(find.text('This session is recorded.'), findsOneWidget);
    await shot(tester, 'client-cm-card-recorded', b);
  });

  // #673: the server names the caller of a password login afterwards. The
  // bar and the card show that name; it is never a vouch.
  test('a caller the server named after a password login is shown by name',
      () {
    useLanguage('en');
    expect(cmBarPeople([_olga], quickSupport: false), ['Olga Operator']);
    expect(
        cmBarText(cmBarPeople([_olga], quickSupport: false)).sentence,
        'Olga Operator is viewing and controlling your computer');
    expect(cmTabLabel(_olga, quickSupport: false), 'Olga Operator');
    CmCaller of(String via) => cmCaller(
        name: 'Olga Operator',
        peerId: 'neodesk-web-k2j4h8',
        vouched: false,
        namedVia: via,
        quickSupport: false,
        offersAllow: false);
    expect(of('console').unknown, isFalse);
    expect(cmConfirmedLine(of('console'), vouched: false, named: true),
        'From the NeoDesk web console');
    expect(cmConfirmedLine(of('desktop'), vouched: false, named: true),
        'From NeoDesk Desktop');
    // No name from the server: what the window says today
    final unnamed = _client(2, 'Olga Operator', 'neodesk-web-k2j4h8');
    expect(cmBarPeople([unnamed], quickSupport: false), ['Someone unknown']);
    expect(cmConfirmedLine(of(''), vouched: false, named: false), isNull);
  });

  // #1184: the organization of the server's branding, as the notification of
  // unattended access names it, only next to a name the server confirmed
  test('the bar names the organization with one confirmed caller only', () {
    useLanguage('en');
    const it = 'Fernhill IT';
    Client client(String name, String peerId,
            {bool vouched = false, String namedVia = '', String? company = it}) =>
        _client(1, name, peerId,
            vouched: vouched, namedVia: namedVia, company: company);
    String bar(List<Client> clients) => cmBarText(
            cmBarPeople(clients, quickSupport: false),
            organization: cmBarOrganization(clients, quickSupport: false))
        .sentence;
    const does = 'is viewing and controlling your computer';
    for (final confirmed in [
      client('Olga Operator', 'neodesk-web-k2j4h8', vouched: true),
      client('Olga Operator', '828416401', namedVia: 'desktop'),
    ]) {
      expect(bar([confirmed]), 'Olga Operator (Fernhill IT) $does');
      expect(bar([confirmed, _client(2, 'Mara', '702118446')]),
          '2 people are connected');
    }
    // The service names none, or is one that doesn't send it
    for (final none in [null, '', ' ']) {
      expect(
          bar([client('Olga Operator', '828416401', namedVia: 'desktop', company: none)]),
          'Olga Operator $does');
    }
    // Nobody confirmed the caller: no organization, also none they claim
    expect(bar([client('Mara', '828416401')]), 'Mara $does');
    expect(bar([client('Olga Operator (Fernhill IT)', '828416401')]),
        'Olga Operator $does');
    expect(bar([client('(Fernhill IT)', '828416401')]), 'Someone unknown $does');
  });

  testWidgets('the bar says the organization once', (tester) async {
    useLanguage('en');
    Future<void> show(String organization) => pumpScreen(
        tester,
        CmBarWindow(
            bar: CmSessionBar(
                brand: const CmBrand(name: 'Fernhill IT'),
                text: cmBarText(['Olga Operator'], organization: organization),
                onStop: () {},
                onExpand: () {})),
        size: const Size(900, 80));
    await show('Fernhill IT');
    expect(find.textContaining('Fernhill IT', findRichText: true), findsOneWidget);
    expect(find.text('Fernhill IT'), findsNothing);
    // A caller nobody confirmed: the hoster's name stays at the left
    await show('');
    expect(find.text('Fernhill IT'), findsOneWidget);
  });

  testWidgets('the window hears where the bar and its panel are',
      (tester) async {
    useLanguage('en');
    final told = <List<Rect>>[];
    Future<void> show(String name, {Widget? panel}) => pumpScreen(
        tester,
        CmBarWindow(
            onParts: told.add,
            bar: CmSessionBar(
                text: cmBarText([name]), onStop: () {}, onExpand: () {}),
            panel: panel),
        size: const Size(760, 472));
    Rect seen(Type part) => tester.getRect(find.byType(part));
    await show('Mara');
    expect(told, [
      [seen(CmSessionBar)]
    ]);
    // A longer sentence makes the bar wider
    await show('Mara Magdalena Jensen');
    expect(told.last, [seen(CmSessionBar)]);
    expect(told.last.single.width, greaterThan(told.first.single.width));
    await show('Mara Magdalena Jensen',
        panel: CmBarPanel(
            title: 'Chat', onClose: () {}, child: const SizedBox()));
    expect(told.last, [seen(CmSessionBar), seen(CmBarPanel)]);
    expect(told, hasLength(3));
    // The card comes: nothing is cut any more
    await tester.pumpWidget(const SizedBox());
    expect(told.last, isEmpty);
  });

  test('a named caller is no vouched caller (#673)', () {
    // What the connection manager sends for a named caller
    final sent = Client.fromJson(_olga.toJson());
    expect(sent.namedVia, 'console');
    expect(sent.vouched, isFalse);
    // Allow in quick support and everything else that asks whether the
    // server vouched see nobody vouched
    expect(cmOffersAllow('password', vouched: sent.vouched), isFalse);
    final caller = cmCaller(
        name: sent.name,
        peerId: sent.peerId,
        vouched: sent.vouched,
        namedVia: sent.namedVia,
        quickSupport: false,
        offersAllow: false);
    expect(cmConfirmedLine(caller, vouched: sent.vouched), isNull);
  });

  forBothThemes('a password session the server named, bar and card',
      (tester, b) async {
    final caller = cmCaller(
        name: _olga.name,
        peerId: _olga.peerId,
        vouched: _olga.vouched,
        namedVia: _olga.namedVia,
        quickSupport: false,
        offersAllow: false);
    await pumpScreen(tester, _bar([_olga], () {}, quickSupport: false),
        size: cmBarSize, brightness: b, accent: fernAccent);
    expect(find.textContaining('Olga Operator', findRichText: true),
        findsOneWidget);
    await shot(tester, 'client-cm-bar-named', b);
    await pumpScreen(
        tester,
        _card([_olga], () {},
            quickSupport: false,
            note: cmConfirmedLine(caller,
                vouched: _olga.vouched, named: _olga.namedVia.isNotEmpty)),
        size: cmCardSize,
        brightness: b,
        accent: fernAccent);
    expect(find.text('From the NeoDesk web console'), findsOneWidget);
    await shot(tester, 'client-cm-card-named', b);
  });
}

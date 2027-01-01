// The connection window (the Desktop app's window while someone connects,
// started with --cm) with a hoster's branding: the hoster's name and
// picture where the main window's title bar shows them, and the "Powered by
// NeoDesk" badge, in each of its three states: the request, the bar during
// a session and the card the bar expands into. NeoDesk mode shows none of
// them.
//
// The window's page (server_page.dart) needs the client core, so the states
// are built from the parts it uses, with the branding as cmBrandOf makes it
// from the branding the client applied.

import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/branding_logo.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_branding.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/models/server_model.dart' show Client;
import 'package:flutter_svg/flutter_svg.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get/get.dart';

import 'fixtures.dart';
import 'harness.dart';

const _cardSize = Size(380, 600);

/// The branding a server sends, as the client stored it.
AppliedBranding _applied({String mode = 'custom', String poweredBy = 'Y'}) =>
    AppliedBranding(
      source: 'server',
      revision: '1764400000000',
      mode: mode,
      poweredBy: poweredBy,
      companyName: fernCompany,
      logo: true,
      phone: '+49 30 5550 1420',
      accentColor: fernAccent,
    );

const _logoKey = ValueKey('fern-logo');

/// The window's branding for [applied], with the hoster's logo.
CmBrand _brand(AppliedBranding applied) => cmBrandOf(applied,
    logo: KeyedSubtree(key: _logoKey, child: fernLogo()));

final _cases = {
  'custom branding with powered_by': _applied(),
  'custom branding without powered_by': _applied(poweredBy: '-'),
  'custom branding from before powered_by': _applied(poweredBy: ''),
};

/// NeoDesk mode, with the hoster's values still stored.
final _neodesk = _applied(mode: 'neodesk', poweredBy: '-');

Widget _card(CmBrand brand, Widget screen) => NdWindowFrame(
      titleBar: NdTitleBar(
        brand: CmTitleBrand(brand: brand, title: 'NeoDesk Desktop'),
        controls: NdWindowControls(onMinimize: () {}),
      ),
      child: screen,
    );

List<CmPermission> _perms() =>
    cmPerms(['input', 'clipboard', 'files', 'sound', 'restart', 'record']);

/// A request from someone the server didn't confirm.
Widget requestScreen(CmBrand brand) {
  final caller = cmCaller(
      name: '',
      peerId: 'neodesk-web-mwwuezpy',
      vouched: false,
      quickSupport: false,
      offersAllow: true);
  return _card(
    brand,
    CmScreen(
      brand: brand,
      onReportAbuse: () {},
      body: SingleChildScrollView(
        padding: const EdgeInsets.fromLTRB(20, 20, 20, 12),
        child: CmRequestBody(
          header: CmHeader(name: caller.name, subtitle: caller.line),
          warning: caller.warning,
          name: caller.name,
          permissions: _perms(),
        ),
      ),
      foot: CmRequestActions(
          onDecline: () {}, onAllow: () {}, onAllowElevated: () {}),
    ),
  );
}

/// The bar at the top of the screen during a session.
Widget barScreen(CmBrand brand) => CmBarWindow(
      bar: CmSessionBar(
        brand: brand,
        text: cmBarText(['Mara Jensen']),
        onChat: () {},
        onStop: () {},
        onExpand: () {},
      ),
    );

/// The card the bar expands into, on its Access tab.
Widget panelScreen(CmBrand brand) => _card(
      brand,
      CmScreen(
        brand: brand,
        onReportAbuse: () {},
        body: Column(crossAxisAlignment: CrossAxisAlignment.stretch, children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(20, 20, 20, 0),
            child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  CmHeader(
                      name: 'Mara Jensen',
                      subtitle: cmConnectedFor(const Duration(minutes: 4))),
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

/// The three states with the window size each has, and the badge's form.
final _states = <String, (Widget Function(CmBrand), Size Function(CmBrand), String)>{
  'request': (requestScreen, (_) => _cardSize, 'nd-powered-by-badge'),
  'bar': (
    barScreen,
    (b) => cmBarWide(b) ? kCmBarWindowWide : kCmBarWindow,
    'nd-powered-by-text'
  ),
  'expanded card': (panelScreen, (_) => _cardSize, 'nd-powered-by-badge'),
};

void main() {
  // The screens' texts are made before pumpScreen sets the language
  setUp(() => useLanguage('en'));

  for (final state in _states.entries) {
    final (build, size, badgeKey) = state.value;
    for (final c in _cases.entries) {
      testWidgets('${state.key}: ${c.key} shows the name, logo and badge',
          (tester) async {
        final brand = _brand(c.value);
        await pumpScreen(tester, build(brand),
            size: size(brand), accent: fernAccent);
        expect(find.text(fernCompany), findsOneWidget);
        expect(find.byKey(_logoKey), findsOneWidget);
        expect(find.byKey(ValueKey(badgeKey)), findsOneWidget);
        // The hoster's picture takes the NeoDesk mark's place; only the
        // badge's line in the bar has the mark
        expect(find.byType(NdLogoMark),
            state.key == 'bar' ? findsOneWidget : findsNothing);
      });
    }

    testWidgets('${state.key}: NeoDesk mode shows no hoster and no badge',
        (tester) async {
      final brand = _brand(_neodesk);
      await pumpScreen(tester, build(brand), size: size(brand));
      expect(find.text(fernCompany), findsNothing);
      expect(find.byKey(_logoKey), findsNothing);
      expect(find.byType(NdPoweredBy), findsNothing);
      expect(find.byType(NdLogoMark), findsOneWidget);
    });
  }

  test('no server branding: NeoDesk own look, as before', () {
    final brand = cmBrandOf(const AppliedBranding());
    expect(brand.named, isFalse);
    expect(brand.poweredBy, isFalse);
    expect(cmBarWide(brand), isFalse);
    expect(cmBarWide(_brand(_applied())), isTrue);
  });

  // #820: the person's own copy of the branding still named the company of
  // an earlier server, while the notification named the server's current
  // one. The window names the company the service sent with the session.
  const oldCompany = 'Lab Support GmbH';
  final stale = AppliedBranding(
      source: 'server',
      revision: '1764000000000',
      mode: 'custom',
      poweredBy: 'Y',
      companyName: oldCompany,
      logo: true);
  CmBrand sessionBrand(AppliedBranding applied, String? company) =>
      cmBrandOf(applied,
          logo: KeyedSubtree(key: _logoKey, child: fernLogo()),
          company: company);

  testWidgets('bar: names the company the service sent, not an old copy',
      (tester) async {
    final brand = sessionBrand(stale, fernCompany);
    await pumpScreen(tester, barScreen(brand),
        size: cmBarWide(brand) ? kCmBarWindowWide : kCmBarWindow,
        accent: fernAccent);
    expect(find.text(fernCompany), findsOneWidget);
    expect(find.text(oldCompany), findsNothing);
    // The stored picture is the old company's
    expect(find.byKey(_logoKey), findsNothing);
  });

  test('the session company wins over the stored branding', () {
    // Same company: the stored picture is the hoster's
    expect(sessionBrand(_applied(), fernCompany).name, fernCompany);
    expect(sessionBrand(_applied(), fernCompany).logo, isNotNull);
    // Nothing stored yet (the person never opened the app)
    final fresh = sessionBrand(const AppliedBranding(), fernCompany);
    expect(fresh.name, fernCompany);
    expect(fresh.logo, isNull);
    // The server has no company now: no name, whatever is stored
    expect(sessionBrand(stale, '').named, isFalse);
    // NeoDesk mode stored, a company on the server now
    expect(sessionBrand(_neodesk, fernCompany).name, fernCompany);
    // A service that sends none: the stored branding, as before
    expect(sessionBrand(stale, null).name, oldCompany);
    expect(sessionBrand(stale, null).logo, isNotNull);
  });

  test('the newest session that carries a company names it', () {
    Client client(int id, String? company) =>
        Client(id, true, false, false, 'Sam Keller', '1', true, true, true)
          ..company = company;
    expect(cmSessionCompany([]), isNull);
    expect(cmSessionCompany([client(1, null)]), isNull);
    expect(cmSessionCompany([client(1, oldCompany), client(2, fernCompany)]),
        fernCompany);
    expect(cmSessionCompany([client(1, fernCompany), client(2, null)]),
        fernCompany);
    // From JSON as the core sends it
    final parsed = Client.fromJson({
      ...client(3, null).toJson(),
      'company': fernCompany,
    });
    expect(parsed.company, fernCompany);
    expect(Client.fromJson(client(4, null).toJson()).company, isNull);
  });

  String assetOf(WidgetTester tester) => (tester
          .widget<SvgPicture>(find.byKey(const ValueKey('nd-powered-by-badge')))
          .bytesLoader as SvgAssetLoader)
      .assetName;

  for (final (b, asset) in [
    (Brightness.light, 'assets/nd-powered-by-light.svg'),
    (Brightness.dark, 'assets/nd-powered-by-dark.svg'),
  ]) {
    testWidgets('the card picks the badge file for its background (${b.name})',
        (tester) async {
      var opened = 0;
      final brand = _brand(_applied());
      await pumpScreen(
          tester,
          _card(
              brand,
              CmScreen(
                  brand: brand,
                  onPoweredBy: () => opened++,
                  onReportAbuse: () {},
                  body: const SizedBox(),
                  foot: CmRequestActions(onDecline: () {}, onAllow: () {}))),
          size: _cardSize,
          brightness: b,
          accent: fernAccent);
      expect(assetOf(tester), asset);
      final badge = find.byKey(const ValueKey('nd-powered-by-badge'));
      expect(tester.getSize(badge).height, kNdPoweredByHeight);
      await tester.tap(badge);
      expect(opened, 1);
    });
  }

  // The badge sits under the buttons: Allow, Decline and the badge stay in
  // view at the window's size, at 100 to 200 % scaling
  for (final scale in [1.0, 1.5, 2.0]) {
    testWidgets(
        'a branded request keeps its buttons and badge in view at '
        '${(scale * 100).round()} %', (tester) async {
      await pumpScreen(tester, requestScreen(_brand(_applied())),
          size: _cardSize, accent: fernAccent);
      tester.view.devicePixelRatio = scale;
      tester.view.physicalSize = _cardSize * scale;
      await tester.pumpAndSettle();
      for (final f in [
        find.widgetWithText(NdButton, tr('nd-allow')),
        find.widgetWithText(NdButton, 'Decline'),
        find.byKey(const ValueKey('nd-powered-by-badge')),
      ]) {
        expect(f, findsOneWidget);
        expect(tester.getRect(f).bottom, lessThanOrEqualTo(_cardSize.height));
      }
    });
  }

  group('the connection manager follows the saved branding', () {
    late Map<String, String> saved;
    final read = BrandingModel.readOption;
    setUp(() {
      saved = {};
      BrandingModel.readOption = (k) => saved[k] ?? '';
      Get.reset();
    });
    tearDown(() {
      BrandingModel.readOption = read;
      Get.reset();
    });

    test('a change the main window saved reaches the window', () {
      final m = BrandingModel.current;
      expect(m.showsPoweredBy, isFalse);
      expect(m.reloadIfSaved(), isFalse, reason: 'nothing changed');
      saved.addAll({
        kOptionBrandingSource: 'server',
        kOptionBrandingRevision: '1764400000000',
        kOptionBrandingMode: 'custom',
        kOptionBrandingPoweredBy: '-',
        kOptionBrandingCompanyName: fernCompany,
        kOptionBrandingAccentColor: fernAccent,
      });
      expect(m.reloadIfSaved(), isTrue);
      expect(m.companyName.value, fernCompany);
      expect(m.accentColor.value, fernAccent);
      expect(m.showsPoweredBy, isTrue);
      expect(cmBrandOf(m.applied).named, isTrue);
      expect(m.reloadIfSaved(), isFalse, reason: 'loaded once per change');
      // The server switched to NeoDesk mode
      saved[kOptionBrandingMode] = 'neodesk';
      expect(m.reloadIfSaved(), isTrue);
      expect(m.showsPoweredBy, isFalse);
      expect(cmBrandOf(m.applied).named, isFalse);
    });
  });

  // The window's own process reads the branding the main window saved
  // (BrandingModel.followSavedFile), so these tests stand in for the saved
  // options with BrandingModel.readOption, as the window reads them.
  group('the hoster picture from the saved branding', () {
    late Directory tmp;
    late String logoPath;
    late Map<String, String> saved;
    final read = BrandingModel.readOption;
    setUpAll(() {
      tmp = Directory.systemTemp.createTempSync('nd-cm-icon');
      logoPath = '${tmp.path}/fern-logo.png';
      File(fernIconPath).copySync(logoPath);
    });
    tearDownAll(() => tmp.deleteSync(recursive: true));
    setUp(() {
      saved = {
        kOptionBrandingSource: kBrandingSourceServer,
        kOptionBrandingRevision: '1764400000000',
        kOptionBrandingMode: 'custom',
        kOptionBrandingPoweredBy: 'Y',
        kOptionBrandingCompanyName: fernCompany,
        kOptionBrandingAccentColor: fernAccent,
        kOptionBrandingLogo: 'Y',
        kOptionBrandingLogoPath: logoPath,
      };
      BrandingModel.readOption = (k) => saved[k] ?? '';
      Get.reset();
    });
    tearDown(() {
      BrandingModel.readOption = read;
      Get.reset();
    });

    /// The paths the window's pictures load, after it is built for
    /// [state] from the saved branding.
    Future<List<String>> shownPaths(WidgetTester tester, String state,
        {Brightness b = Brightness.light}) async {
      final (build, size, _) = _states[state]!;
      // As in the window, an Obx follows the branding: the logo's file is
      // found after the model loads
      await pumpScreen(tester, Obx(() => build(currentCmBrand())),
          size: size(currentCmBrand()), brightness: b, accent: fernAccent);
      await settleFileImages(tester);
      return [
        for (final e in find.byType(BrandingLogoImage).evaluate())
          (e.widget as BrandingLogoImage).path
      ];
    }

    for (final b in Brightness.values) {
      for (final state in _states.keys) {
        testWidgets('$state shows the saved icon (${b.name})', (tester) async {
          saved[kOptionBrandingIconPath] = fernIconPath;
          expect(await shownPaths(tester, state, b: b), [fernIconPath]);
          // A square place, 18 px like the main window's title bar
          expect(
              tester.getSize(find.descendant(
                  of: find.byType(BrandingLogoImage),
                  matching: find.byType(Image))),
              const Size(18, 18));
          expect(find.text(fernCompany), findsOneWidget);
          await shot(tester,
              'client-cm-branded-${state.replaceAll(' ', '-')}-icon', b);
        });

        testWidgets('$state shows the logo without an icon (${b.name})',
            (tester) async {
          expect(await shownPaths(tester, state, b: b), [logoPath]);
        });
      }
    }

    testWidgets('NeoDesk mode drops a saved icon', (tester) async {
      saved[kOptionBrandingIconPath] = fernIconPath;
      saved[kOptionBrandingMode] = 'neodesk';
      for (final state in _states.keys) {
        expect(await shownPaths(tester, state), isEmpty, reason: state);
        expect(find.text(fernCompany), findsNothing);
      }
    });

    testWidgets('a saved icon that is not a PNG is not shown', (tester) async {
      final bad = File('${tmp.path}/bad.png')..writeAsStringSync('<svg/>');
      saved[kOptionBrandingIconPath] = bad.path;
      expect(await shownPaths(tester, 'bar'), [logoPath]);
    });

    test('follows the icon the main window saves, like the logo', () {
      final m = BrandingModel.current;
      String picture() => (currentCmBrand().logo as BrandingLogoImage).path;
      expect(m.hasIcon.value, isFalse);
      // The server sent an icon: the main window saved its path
      saved[kOptionBrandingIconPath] = fernIconPath;
      expect(m.reloadIfSaved(), isTrue);
      expect(m.hasIcon.value, isTrue);
      expect(picture(), fernIconPath);
      // The next answer had none
      saved[kOptionBrandingIconPath] = '';
      expect(m.reloadIfSaved(), isTrue);
      expect(m.hasIcon.value, isFalse);
      // NeoDesk mode with the path still saved
      saved[kOptionBrandingIconPath] = fernIconPath;
      saved[kOptionBrandingMode] = 'neodesk';
      expect(m.reloadIfSaved(), isTrue);
      expect(m.hasIcon.value, isFalse);
      expect(currentCmBrand().logo, isNull);
    });
  });

  for (final b in Brightness.values) {
    for (final state in _states.entries) {
      final (build, size, _) = state.value;
      testWidgets('connection window ${state.key}, branded (${b.name})',
          (tester) async {
        final brand = _brand(_applied());
        await pumpScreen(tester, build(brand),
            size: size(brand), brightness: b, accent: fernAccent);
        await shot(tester,
            'client-cm-branded-${state.key.replaceAll(' ', '-')}', b);
      });
    }
  }

  // The main window at its first size (1086 x 713) with a notice and the
  // chat entry, as a client that isn't installed shows Home: the column
  // scrolls, the badge stays in view at its foot.
  for (final b in Brightness.values) {
    testWidgets('Home keeps the badge in view at the first size (${b.name})',
        (tester) async {
      const size = Size(1086, 713);
      final column = ThisComputerColumn(
        id: '518204736',
        password: 'k7m2qx9w',
        status: HomeStatus(
            NdStatusKind.good, tr('nd-home-status-ready', [fernServer])),
        onNewPassword: () async {},
        notices: [
          NdNotice(
              tone: NdTone.warning,
              text: 'NeoDesk isn\'t installed. Others can only connect '
                  'while this window is open.',
              action: NdButton(
                  label: 'Install', size: NdButtonSize.sm, onPressed: () {})),
        ],
        chat: Padding(
          padding: const EdgeInsets.only(top: 16),
          child: NdButton(
              label: tr('nd-chat-open'),
              icon: NdIcons.chat,
              block: true,
              onPressed: () {}),
        ),
        support: const HomeSupportContact(
            company: fernCompany,
            phone: '+49 30 5550 1420',
            email: 'help@fernhill.example',
            website: 'https://fernhill.example'),
        poweredBy: NdPoweredBy(onOpen: () {}),
      );
      await pumpScreen(
          tester,
          mainWindow(HomeLayout(left: column, right: const SizedBox()),
              branded: true),
          size: size,
          brightness: b,
          accent: fernAccent);
      final badge = find.byKey(const ValueKey('nd-powered-by-badge'));
      expect(badge, findsOneWidget);
      expect(tester.getRect(badge).bottom, lessThanOrEqualTo(size.height));
      expect(tester.getRect(badge).top, greaterThan(0));
      await shot(tester, 'client-home-branded-first-size', b);
      // The contact details are still there, above it
      await tester.scrollUntilVisible(find.text('help@fernhill.example'), 50,
          scrollable: find.byType(Scrollable).first);
      expect(tester.getRect(find.text('help@fernhill.example')).bottom,
          lessThan(tester.getRect(badge).top));
    });
  }
}

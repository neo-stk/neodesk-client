// The "Powered by NeoDesk" badge: when the branding the client applied
// asks for it (poweredByBadgeShown), and how the windows show it.

import 'package:flutter/material.dart';
import 'package:flutter/semantics.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/desktop/pages/settings/settings_widgets.dart';
import 'package:flutter_hbb/models/branding_model.dart';
import 'package:flutter_hbb/onboarding/onboarding_service.dart';
import 'package:flutter_hbb/onboarding/quick_support_view.dart';
import 'package:flutter_svg/flutter_svg.dart';
import 'package:flutter_test/flutter_test.dart';

import 'fixtures.dart';
import 'harness.dart';

/// Custom branding as a server with modes sends it.
AppliedBranding _custom({String mode = 'custom', String poweredBy = 'Y'}) =>
    AppliedBranding(
      source: 'server',
      revision: '1764400000000',
      mode: mode,
      poweredBy: poweredBy,
      companyName: fernCompany,
      phone: '+49 30 5550 1420',
      accentColor: fernAccent,
    );

/// Custom mode before the hoster saved Client Branding: the NeoDesk
/// defaults, revision "0". Only the mode and powered_by make it custom.
AppliedBranding _customDefaults({String poweredBy = 'Y'}) => AppliedBranding(
      source: 'server',
      revision: '0',
      mode: 'custom',
      poweredBy: poweredBy,
      companyName: 'NeoDesk',
      accentColor: kServerDefaultAccent,
    );

/// Branding from a server from before mode and powered_by.
AppliedBranding _older({
  String revision = '1764400000000',
  String companyName = fernCompany,
  bool logo = false,
  String phone = '',
  String email = '',
  String website = '',
  String accentColor = kServerDefaultAccent,
  String poweredBy = '-',
}) =>
    AppliedBranding(
      source: 'server',
      revision: revision,
      poweredBy: poweredBy,
      companyName: companyName,
      logo: logo,
      phone: phone,
      email: email,
      website: website,
      accentColor: accentColor,
    );

void main() {
  group('poweredByBadgeShown', () {
    test('custom branding with powered_by true shows the badge', () {
      expect(poweredByBadgeShown(_custom()), isTrue);
      // Custom mode with every field left at the NeoDesk default
      expect(poweredByBadgeShown(_customDefaults()), isTrue);
    });

    test('custom branding without powered_by shows the badge', () {
      expect(poweredByBadgeShown(_custom(poweredBy: '-')), isTrue);
      expect(poweredByBadgeShown(_customDefaults(poweredBy: '-')), isTrue);
      // Branding applied before the client knew about the field
      expect(poweredByBadgeShown(_custom(poweredBy: '')), isTrue);
    });

    test('custom branding with powered_by false hides the badge', () {
      expect(poweredByBadgeShown(_custom(poweredBy: 'N')), isFalse);
    });

    test('NeoDesk branding never shows the badge', () {
      expect(poweredByBadgeShown(_custom(mode: 'neodesk')), isFalse);
      expect(poweredByBadgeShown(_custom(mode: 'neodesk', poweredBy: '-')),
          isFalse);
      // No server branding applied: nothing the server sent counts
      expect(poweredByBadgeShown(const AppliedBranding()), isFalse);
      expect(
          poweredByBadgeShown(const AppliedBranding(
              revision: '1764400000000',
              mode: 'custom',
              poweredBy: 'Y',
              companyName: fernCompany)),
          isFalse);
    });

    test('an older server with its own name, logo, contact or accent shows it',
        () {
      expect(poweredByBadgeShown(_older()), isTrue);
      expect(poweredByBadgeShown(_older(poweredBy: '')), isTrue);
      for (final b in [
        _older(companyName: 'NeoDesk', logo: true),
        _older(companyName: 'NeoDesk', phone: '+49 30 5550 1420'),
        _older(companyName: 'NeoDesk', email: 'help@fernhill.example'),
        _older(companyName: 'NeoDesk', website: 'fernhill.example'),
        _older(companyName: 'NeoDesk', accentColor: fernAccent),
      ]) {
        expect(poweredByBadgeShown(b), isTrue);
      }
    });

    test('an older server with NeoDesk branding does not show it', () {
      expect(poweredByBadgeShown(_older(companyName: 'NeoDesk')), isFalse);
      expect(poweredByBadgeShown(_older(companyName: 'neodesk ')), isFalse);
      expect(
          poweredByBadgeShown(
              _older(companyName: 'NeoDesk', accentColor: '#4F6EF7')),
          isFalse);
      // Revision "0": Client Branding was never saved
      expect(poweredByBadgeShown(_older(revision: '0')), isFalse);
    });
  });

  String assetOf(WidgetTester tester) => (tester
          .widget<SvgPicture>(find.byKey(const ValueKey('nd-powered-by-badge')))
          .bytesLoader as SvgAssetLoader)
      .assetName;

  for (final (b, asset) in [
    (Brightness.light, 'assets/nd-powered-by-light.svg'),
    (Brightness.dark, 'assets/nd-powered-by-dark.svg'),
  ]) {
    testWidgets('Home shows the badge under the contact details (${b.name})',
        (tester) async {
      var opened = 0;
      await pumpScreen(
          tester,
          ThisComputerColumn(
            id: '418205739',
            password: 'k7m2qx9w',
            status: const HomeStatus(NdStatusKind.good, 'Ready'),
            support: const HomeSupportContact(
                company: fernCompany, phone: '+49 30 5550 1420'),
            poweredBy: NdPoweredBy(onOpen: () => opened++),
          ),
          size: const Size(392, 720),
          brightness: b,
          accent: fernAccent);
      final badge = find.byKey(const ValueKey('nd-powered-by-badge'));
      expect(badge, findsOneWidget);
      // The file for the background, at the smallest size the brand allows
      expect(assetOf(tester), asset);
      expect(tester.getSize(badge).height, 48);
      expect(
          tester.getTopLeft(badge).dy,
          greaterThan(tester.getBottomLeft(find.text('+49 30 5550 1420')).dy +
              kNdPoweredByClearSpace));
      await tester.tap(badge);
      expect(opened, 1);
    });
  }

  testWidgets('the badge is a link named Powered by NeoDesk', (tester) async {
    final semantics = tester.ensureSemantics();
    await pumpScreen(tester, Center(child: NdPoweredBy(onOpen: () {})),
        size: const Size(400, 200));
    final node =
        tester.getSemantics(find.bySemanticsLabel('Powered by NeoDesk'));
    expect(node.hint, 'neode.sk');
    expect(node.getSemanticsData().hasAction(SemanticsAction.tap), isTrue);
    semantics.dispose();
  });

  testWidgets('the short form is the mark with the text in German',
      (tester) async {
    await pumpScreen(
        tester,
        Center(
            child: NdPoweredBy(form: NdPoweredByForm.compact, onOpen: () {})),
        size: const Size(400, 200),
        lang: 'de');
    expect(find.byKey(const ValueKey('nd-powered-by-badge')), findsNothing);
    expect(find.text('Bereitgestellt von NeoDesk'), findsOneWidget);
    expect(find.byType(NdLogoMark), findsOneWidget);
  });

  testWidgets('quick support shows the short form under its buttons',
      (tester) async {
    var opened = 0;
    await pumpScreen(
        tester,
        QuickSupportView(
          state: const OnboardingState(
              phase: OnboardingPhase.supportWaiting,
              server: fernServer,
              company: fernCompany,
              supporterName: 'Mara Jensen'),
          poweredBy: NdPoweredBy(
              form: NdPoweredByForm.compact, onOpen: () => opened++),
          onAllow: (_) {},
          onDecline: () {},
          onCancel: () {},
          onClose: () {},
          onRetry: () {},
        ),
        size: const Size(480, 720));
    final line = find.text('Powered by NeoDesk');
    expect(line, findsOneWidget);
    expect(tester.getTopLeft(line).dy,
        greaterThan(tester.getBottomLeft(find.text('Cancel')).dy));
    await tester.tap(line);
    expect(opened, 1);
  });

  testWidgets('About shows the badge under the copyright', (tester) async {
    await pumpScreen(
        tester,
        AboutView(
          facts: const AboutFacts(
              version: '1.5.0',
              buildDate: '20 Nov 2026',
              id: '418205739',
              fingerprint: '8f3a 61c2 d09b 4e77'),
          onViewLicence: () {},
          onSource: () {},
          onUpstream: () {},
          onCheckUpdates: () {},
          poweredBy: NdPoweredBy(onOpen: () {}),
        ),
        size: const Size(900, 760));
    final badge = find.byKey(const ValueKey('nd-powered-by-badge'));
    expect(badge, findsOneWidget);
    expect(
        tester.getTopLeft(badge).dy,
        greaterThan(
            tester.getBottomLeft(find.text(tr('nd-about-copyright'))).dy));
  });
}

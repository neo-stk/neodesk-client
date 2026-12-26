// The full desktop client under the organization's policy: ask_always
// offers Allow whatever the approve mode, and the settings page says in
// one read-only line that the organization's rule decides.

import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_hbb/desktop/pages/desktop_setting_page.dart'
    show
        consolePasswordEndedLine,
        orgApprovalLine,
        passwordAgainLine,
        unattendedOffLine,
        wazuhNoticeLine;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  test('ask_always offers Allow even when this computer takes passwords only',
      () {
    expect(cmOffersAllow('password', vouched: false), isFalse);
    expect(cmOffersAllow('password', vouched: false, askAlways: true), isTrue);
    expect(cmOffersAllow('click', vouched: false), isTrue);
  });

  test('the settings page names the organization\'s rule only when one applies',
      () {
    useLanguage('en');
    expect(orgApprovalLine('ask_always'),
        "Your organization's policy decides how sessions to this computer are accepted.");
    expect(orgApprovalLine('vouched'), orgApprovalLine('ask_always'));
    expect(orgApprovalLine(''), isNull);
    expect(orgApprovalLine('something else'), isNull);
    useLanguage('de');
    expect(orgApprovalLine('ask_always'),
        'Die Richtlinie deiner Organisation legt fest, wie Sitzungen auf diesem Computer angenommen werden.');
    useLanguage('en');
  });

  test('the settings page says why the permanent password lets nobody in',
      () {
    useLanguage('en');
    expect(unattendedOffLine('off'),
        "Your IT switched unattended access off for this computer, so its permanent password lets nobody in. The one-time password and accepting each session here still work.");
    expect(unattendedOffLine('something else'), unattendedOffLine('off'));
    expect(unattendedOffLine(''), isNull);
    expect(unattendedOffLine('on'), isNull);
    useLanguage('de');
    expect(unattendedOffLine('off'),
        'Deine IT hat den unbeaufsichtigten Zugriff für diesen Computer ausgeschaltet, deshalb lässt sein permanentes Passwort niemanden herein. Das Einmalpasswort und das Akzeptieren jeder Sitzung hier funktionieren weiter.');
    useLanguage('en');
  });

  test('the window says when a move ended the former server\'s password', () {
    useLanguage('en');
    expect(consolePasswordEndedLine('ended', permanentSet: false),
        'The password your former server set for this computer was removed. You can set your own under Settings, Security.');
    expect(consolePasswordEndedLine('ended', permanentSet: true), isNull);
    expect(consolePasswordEndedLine('active', permanentSet: true), isNull);
    expect(consolePasswordEndedLine('', permanentSet: false), isNull);
  });

  test('the home page asks for what a first install left until it is set', () {
    String? line(String option, {bool password = false, bool twoFactor = false}) =>
        passwordAgainLine(option,
            permanentSet: password, twoFactorSet: twoFactor);
    useLanguage('de');
    expect(line('show'),
        'Lege das permanente Passwort für diesen Computer unter Einstellungen, Sicherheit noch einmal fest.');
    expect(line('show-2fa'),
        'Lege das permanente Passwort und die Zwei-Faktor-Authentifizierung für diesen Computer unter Einstellungen, Sicherheit noch einmal fest.');
    useLanguage('en');
    expect(line('show', twoFactor: true),
        'Set the permanent password for this computer again under Settings, Security.');
    expect(line('show', password: true), isNull);
    const both =
        'Set the permanent password and two-factor authentication for this computer again under Settings, Security.';
    expect(line('show-2fa'), both);
    expect(line('show-2fa', password: true), both);
    expect(line('show-2fa', twoFactor: true), both);
    expect(line('show-2fa', password: true, twoFactor: true), isNull);
    expect(line('closed'), isNull);
    expect(line(''), isNull);
  });

  test('the home page says what became of a former server\'s Wazuh agent', () {
    useLanguage('en');
    expect(wazuhNoticeLine('taken-over'),
        'Your NeoDesk server now manages the Wazuh agent on this computer. Your former server managed it before.');
    expect(wazuhNoticeLine('removed'),
        'Your NeoDesk server removed the Wazuh agent that your former server managed on this computer.');
    expect(wazuhNoticeLine(''), isNull);
  });
}

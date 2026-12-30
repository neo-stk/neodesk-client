// The status line of Home says what the service and the server report
// about this computer: ready, waiting for approval, key refused, or that
// the server can't be reached, and nothing else for each.

import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/desktop/pages/home/home_status.dart';
import 'package:flutter_hbb/desktop/pages/home/home_widgets.dart';
import 'package:flutter_hbb/models/state_model.dart' show SvcStatus;
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

const _server = '10.10.10.74';
const _cantReach = "Can't reach 10.10.10.74.";
const _approval = 'Waiting for an admin to approve this computer.';

HomeStatus _of(SvcStatus status,
        {String standing = '', String reason = 'offline'}) =>
    homeStatusOf(HomeStatusFacts(
        server: _server, status: status, standing: standing, reason: reason));

void main() {
  setUp(() => useLanguage('en'));

  test('a computer the signal server took is ready', () {
    final s = _of(SvcStatus.ready, reason: 'ready');
    expect(s.kind, NdStatusKind.good);
    expect(s.text, 'Ready. Connected to 10.10.10.74');
    // An enrollment answer from before the approval does not hide it.
    final late = _of(SvcStatus.ready,
        standing: '{"enrollment":"pending"}', reason: 'ready');
    expect(late.text, 'Ready. Connected to 10.10.10.74');
  });

  test('a refused key says so instead of "can\'t reach"', () {
    final s = _of(SvcStatus.notReady, standing: '{"signal":"refused"}');
    expect(s.kind, NdStatusKind.bad);
    expect(
        s.text,
        "10.10.10.74 doesn't accept this computer's new key. Ask your "
        'admin to approve it or to delete the device in the console.');
    expect(s.linkLabel, isNull);
  });

  test('an unreachable server names the proxy that was tried', () {
    HomeStatus of(SvcStatus status, {VoidCallback? onProxySettings}) =>
        homeStatusOf(
            HomeStatusFacts(
                server: _server,
                status: status,
                proxy: homeProxyName('http://me:s/e@cret@proxy.lan:3128/')),
            onTryNow: () {},
            onProxySettings: onProxySettings);
    void open() {}
    final s = of(SvcStatus.notReady, onProxySettings: open);
    expect(s.text,
        "Can't reach 10.10.10.74 through the proxy proxy.lan:3128.");
    expect(s.linkLabel, 'Proxy settings');
    expect(s.onLink, open);
    // Where the person can't change it, there is nothing to press
    expect(of(SvcStatus.notReady).linkLabel, isNull);
    expect(of(SvcStatus.ready).text, 'Ready. Connected to 10.10.10.74');
  });

  test("a proxy that can't be used is named instead of the server", () {
    HomeStatus of(SvcStatus status, String reason,
            {VoidCallback? onProxySettings}) =>
        homeStatusOf(
            HomeStatusFacts(
                server: _server,
                status: status,
                reason: reason,
                proxy: homeProxyName('me:s3cret')),
            onProxySettings: onProxySettings);
    void open() {}
    final s =
        of(SvcStatus.notReady, 'proxy_unusable', onProxySettings: open);
    expect(s.kind, NdStatusKind.bad);
    expect(s.text, "Can't reach the proxy. Check it under Settings > Server.");
    expect(s.linkLabel, 'Proxy settings');
    expect(s.onLink, open);
    // The service still reports connecting after the first failed attempt.
    final first =
        of(SvcStatus.connecting, 'proxy_unusable', onProxySettings: open);
    expect(first.kind, NdStatusKind.bad);
    expect(first.text, s.text);
    expect(first.linkLabel, 'Proxy settings');
    expect(first.onLink, open);
    expect(of(SvcStatus.connecting, 'proxy_unusable').linkLabel, isNull);
    // Where the person can't change it, there is nothing to press
    expect(of(SvcStatus.notReady, 'proxy_unusable').linkLabel, isNull);
    // It works again
    expect(of(SvcStatus.ready, 'ready').text,
        'Ready. Connected to 10.10.10.74');
  });

  test('a proxy is named by host and port alone', () {
    for (final (typed, shown) in [
      ('10.0.0.1:1080', '10.0.0.1:1080'),
      ('socks5://10.0.0.1:1080', '10.0.0.1:1080'),
      (' https://user:pw@proxy.lan:443 ', 'proxy.lan:443'),
      ('user:p@ss/w?rd@proxy.lan', 'proxy.lan'),
      ('http://[fd00::1]:3128/path', '[fd00::1]:3128'),
      ('', ''),
    ]) {
      expect(homeProxyName(typed), shown, reason: typed);
    }
  });

  test('waiting for approval, whichever server part says it', () {
    for (final (standing, reason) in [
      ('{"signal":"pending"}', 'offline'),
      ('{"enrollment":"pending"}', 'offline'),
      ('', 'deployment_required'),
    ]) {
      final s = _of(SvcStatus.notReady, standing: standing, reason: reason);
      expect(s.kind, NdStatusKind.wait, reason: standing + reason);
      expect(s.text, _approval, reason: standing + reason);
    }
  });

  test('a service that is not running is not the server', () {
    final s = _of(SvcStatus.notReady, reason: 'ipc_disconnected');
    expect(s.kind, NdStatusKind.bad);
    expect(s.text, "The NeoDesk service isn't running on this computer.");
    // Only an installed client has a service to start
    expect(s.linkLabel, isNull);
    var started = false;
    final installed = homeStatusOf(
        const HomeStatusFacts(
            server: _server,
            status: SvcStatus.notReady,
            reason: 'ipc_disconnected'),
        onStartService: () => started = true);
    expect(installed.linkLabel, 'Start the service');
    installed.onLink!();
    expect(started, isTrue);
  });

  test('a service that is not running says so in German', () {
    useLanguage('de');
    final s = _of(SvcStatus.notReady, reason: 'ipc_disconnected');
    expect(s.text, 'Der NeoDesk-Dienst läuft auf diesem Computer nicht.');
    final installed = homeStatusOf(
        const HomeStatusFacts(
            server: _server,
            status: SvcStatus.notReady,
            reason: 'ipc_disconnected'),
        onStartService: () {});
    expect(installed.linkLabel, 'Dienst starten');
  });

  test("only a server without any answer is \"can't reach\"", () {
    final s = _of(SvcStatus.notReady);
    expect(s.kind, NdStatusKind.bad);
    expect(s.text, _cantReach);
    expect(s.linkLabel, 'Try now');
    expect(_of(SvcStatus.connecting).text, 'Connecting to 10.10.10.74');
  });

  test('blocked and removed come before the rest', () {
    final banned = _of(SvcStatus.ready,
        standing: '{"banned":true,"signal":"refused"}', reason: 'ready');
    expect(banned.text, '10.10.10.74 has blocked this computer.');
    final removed = _of(SvcStatus.notReady,
        standing:
            '{"enrollment":"rejected","reason":"Device has been removed"}');
    expect(removed.text,
        'This computer was removed from 10.10.10.74. The server says: Device has been removed');
  });

  test('paused and no server need no server answer', () {
    final off = homeStatusOf(const HomeStatusFacts(
        server: _server, status: SvcStatus.ready, serviceStopped: true));
    expect(off.kind, NdStatusKind.offline);
    expect(off.text,
        "Paused. This computer doesn't accept connections right now.");
    expect(off.linkLabel, 'Accept connections');
    final none = homeStatusOf(const HomeStatusFacts(
        server: '', status: SvcStatus.notReady, noServer: true));
    expect(none.text, 'No server is set up.');
  });

  test('the same cases as the tray menu', () {
    // home_status_cases.txt is shared with src/tray_model.rs, so Home and
    // the tray menu name the same state for the same facts.
    String withSaid(String text, String said) => said.isEmpty
        ? text
        : '$text ${tr('nd-home-status-server-says', [said])}';
    var count = 0;
    for (final raw in File('test/nd/home_status_cases.txt').readAsLinesSync()) {
      final line = raw.trim();
      if (line.isEmpty || line.startsWith('#')) continue;
      final parts = line.split('=>');
      final facts = <String, String>{};
      for (final token in parts[0].trim().split(RegExp(r'\s+'))) {
        final i = token.indexOf('=');
        facts[token.substring(0, i)] = token.substring(i + 1);
      }
      final standing = <String, dynamic>{
        if (facts['banned'] == '1') 'banned': true,
        if ((facts['enrollment'] ?? '').isNotEmpty)
          'enrollment': facts['enrollment'],
        if ((facts['said'] ?? '').isNotEmpty) 'reason': facts['said'],
        if ((facts['signal'] ?? '').isNotEmpty) 'signal': facts['signal'],
      };
      final status = switch (facts['status']) {
        'ready' => SvcStatus.ready,
        'connecting' => SvcStatus.connecting,
        _ => SvcStatus.notReady,
      };
      final noServer = facts['noserver'] == '1';
      final server = noServer ? '' : _server;
      final said = facts['said'] ?? '';
      final want = switch (parts[1].trim()) {
        'off' => tr('nd-home-status-paused'),
        'no-server' => tr('nd-home-status-no-server'),
        'banned' => withSaid(tr('nd-home-status-banned', [server]), said),
        'removed' => withSaid(tr('nd-home-status-removed', [server]), said),
        'key-refused' => tr('nd-home-status-key-refused', [server]),
        'ready' => tr('nd-home-status-ready', [server]),
        'approval' => tr('nd-home-status-approval'),
        'no-service' => tr('nd-home-status-no-service'),
        'connecting' => tr('nd-home-status-connecting', [server]),
        'offline' => tr('nd-home-status-offline', [server]),
        final other => fail('unknown state $other in $line'),
      };
      final got = homeStatusOf(HomeStatusFacts(
        server: server,
        status: status,
        reason: facts['reason'] ?? '',
        standing: standing.isEmpty ? '' : jsonEncode(standing),
        serviceStopped: facts['stopped'] == '1',
        noServer: noServer,
      ));
      expect(got.text, want, reason: line);
      count++;
    }
    expect(count, greaterThanOrEqualTo(10));
  });

  forBothThemes('a service that is not running greys the ID and password',
      (tester, b) async {
    Future<void> pump(bool unavailable) => pumpScreen(
        tester,
        Padding(
          padding: const EdgeInsets.all(24),
          child: SizedBox(
              width: 392,
              height: 560,
              child: ThisComputerColumn(
                id: '418205739',
                password: 'k7m2qx9w',
                status:
                    _of(SvcStatus.notReady, reason: 'ipc_disconnected'),
                onNewPassword: () async {},
                unavailable: unavailable,
              )),
        ),
        size: const Size(440, 620),
        brightness: b);
    IgnorePointer guard() => tester.widget<IgnorePointer>(find
        .ancestor(
            of: find.text(tr('nd-home-id')),
            matching: find.byType(IgnorePointer))
        .first);

    await pump(true);
    await shot(tester, 'client-home-service-down', b);
    expect(guard().ignoring, isTrue, reason: 'the ID can still be copied');
    expect(find.text(tr('nd-home-hint')), findsNothing);
    await pump(false);
    expect(guard().ignoring, isFalse);
    expect(find.text(tr('nd-home-hint')), findsOneWidget);
  });

  forBothThemes('home status, key refused', (tester, b) async {
    await pumpScreen(
        tester,
        Padding(
          padding: const EdgeInsets.all(24),
          child: SizedBox(
              width: 392,
              child: HomeStatusLine(
                  status: _of(SvcStatus.notReady,
                      standing: '{"signal":"refused"}'))),
        ),
        size: const Size(440, 140),
        brightness: b);
    await shot(tester, 'client-home-status-key-refused', b);
  });
}

import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show globalKey, translate;
import 'package:flutter_hbb/common/theme/nd_theme.dart';
import 'package:flutter_hbb/common/widgets/login.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

import 'nd/harness.dart';

class _LoginServer extends Fake implements RustdeskImpl {
  _LoginServer(this.api, this.options, this.status, {this.pending});

  final String api;
  final Object options;
  final Completer<void>? pending;
  final int status;
  final requests = <({String url, String method})>[];

  @override
  String mainGetLocalOption({required String key, dynamic hint}) => '';

  @override
  Future<String> mainGetApiServer({dynamic hint}) async => api;

  @override
  Future<void> mainHttpRequest(
      {required String url,
      required String method,
      String? body,
      required String header,
      dynamic hint}) async {
    requests.add((url: url, method: method));
  }

  @override
  Future<String?> mainGetHttpStatus({required String url, dynamic hint}) async {
    await pending?.future;
    return jsonEncode({
      'status_code': status,
      'body': jsonEncode(options),
      'headers': {},
    });
  }

  @override
  Future<void> mainAccountAuthCancel({dynamic hint}) async {}
}

Future<void> _mount(WidgetTester tester, _LoginServer server) async {
  platformFFI.setBindingForTesting(server);
  useLanguage('en');
  await tester.pumpWidget(MaterialApp(
    navigatorKey: globalKey,
    theme: NdTheme.theme(Brightness.light, desktop: true),
    home: const Scaffold(),
  ));
}

Future<void> _close(WidgetTester tester, Future<bool?> result) async {
  globalKey.currentState?.pop();
  await tester.pumpAndSettle();
  await result;
}

void main() {
  final cases = [
    (
      name: 'browser-only response hides the account form',
      options: ['common-oidc/[{"name":"NeoDesk"}]'],
      status: 200,
      password: false,
      neodesk: true,
      external: false,
      blocked: false,
    ),
    (
      name: 'advertising both methods keeps the account form',
      options: ['', 'common-oidc/[{"name":"NeoDesk"}]'],
      status: 200,
      password: true,
      neodesk: true,
      external: false,
      blocked: false,
    ),
    (
      name: 'password-only response keeps the fallback form',
      options: [''],
      status: 200,
      password: true,
      neodesk: false,
      external: false,
      blocked: false,
    ),
    (
      name: 'an unusable browser option keeps the fallback form',
      options: ['common-oidc/[{"name":" "}]'],
      status: 200,
      password: true,
      neodesk: false,
      external: false,
      blocked: false,
    ),
    (
      name: 'a failed request keeps the fallback form',
      options: <String>[],
      status: 503,
      password: true,
      neodesk: false,
      external: false,
      blocked: false,
    ),
    (
      name: 'only an external provider offers its button without a separator',
      options: ['common-oidc/[{"name":"Keycloak"}]'],
      status: 200,
      password: false,
      neodesk: false,
      external: true,
      blocked: false,
    ),
    (
      name: 'no method shows the reason instead of account fields',
      options: {'methods': [], 'reason': 'password_signin_off'},
      status: 200,
      password: false,
      neodesk: false,
      external: false,
      blocked: true,
    ),
  ];

  for (final (index, scenario) in cases.indexed) {
    testWidgets(scenario.name, (tester) async {
      final server = _LoginServer(
          'https://desk-$index.example', scenario.options, scenario.status);
      await _mount(tester, server);

      final result = loginDialog();
      try {
        await tester.pumpAndSettle();
        expect(server.requests,
            [(url: '${server.api}/api/login-options', method: 'get')]);
        expect(find.byType(NdLoginDialog), findsOneWidget);
        expect(find.byType(NdNeoDeskSignInButton),
            scenario.neodesk ? findsOneWidget : findsNothing);
        expect(find.byType(ButtonOP),
            scenario.external ? findsOneWidget : findsNothing);
        if (scenario.external) {
          expect(tester.widget<ButtonOP>(find.byType(ButtonOP)).op, 'Keycloak');
          expect(find.text(translate('or')), findsNothing);
        }
        final unavailable = find.text(translate('nd-sign-in-unavailable'));
        expect(unavailable, scenario.blocked ? findsOneWidget : findsNothing);
        if (scenario.blocked) {
          final message = tester.widget<Text>(unavailable);
          expect(message.style?.fontSize, 12);
          expect(message.textAlign, TextAlign.center);
        }
        final expectedFields =
            scenario.password ? findsOneWidget : findsNothing;
        expect(find.widgetWithText(NdField, translate('Username')),
            expectedFields);
        expect(find.widgetWithText(NdField, translate('Password')),
            expectedFields);
        expect(find.widgetWithText(NdButton, translate('nd-sign-in')),
            expectedFields);
      } finally {
        await _close(tester, result);
      }
    });
  }

  testWidgets(
      'a first open waits before showing fields or an unavailable message',
      (tester) async {
    final pending = Completer<void>();
    final server =
        _LoginServer('https://first-open.example', [''], 200, pending: pending);
    await _mount(tester, server);
    final result = loginDialog();
    try {
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));
      expect(server.requests, hasLength(1));
      expect(find.byType(NdLoginDialog), findsOneWidget);
      expect(find.byType(LinearProgressIndicator), findsOneWidget);
      expect(find.byType(NdField), findsNothing);
      expect(find.text(translate('nd-sign-in-unavailable')), findsNothing);
      pending.complete();
      await tester.pumpAndSettle();
      expect(
          find.widgetWithText(NdField, translate('Password')), findsOneWidget);
    } finally {
      if (!pending.isCompleted) pending.complete();
      await _close(tester, result);
    }
  });

  testWidgets(
      'reopening draws the cached answer while refreshing the same server',
      (tester) async {
    const api = 'https://reopen.example';
    await _mount(
        tester, _LoginServer(api, ['common-oidc/[{"name":"NeoDesk"}]'], 200));
    final first = loginDialog();
    try {
      await tester.pumpAndSettle();
      expect(find.byType(NdNeoDeskSignInButton), findsOneWidget);
    } finally {
      await _close(tester, first);
    }
    final pending = Completer<void>();
    final server = _LoginServer(api, [], 503, pending: pending);
    platformFFI.setBindingForTesting(server);
    final again = loginDialog();
    try {
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 200));
      expect(server.requests, hasLength(1));
      expect(find.byType(NdNeoDeskSignInButton), findsOneWidget);
      expect(find.byType(NdField), findsNothing);
      pending.complete();
      await tester.pumpAndSettle();
      expect(find.byType(NdNeoDeskSignInButton), findsNothing);
      expect(
          find.widgetWithText(NdField, translate('Password')), findsOneWidget);
    } finally {
      if (!pending.isCompleted) pending.complete();
      await _close(tester, again);
    }
  });
}

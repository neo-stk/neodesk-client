// The account's token goes only to the API server it signed in on. After a
// join to another server the app kept the old account and sent its token to
// the new server's API (address book, Computers).

import 'dart:async';

import 'package:flutter_hbb/models/account_server.dart';
import 'package:flutter_test/flutter_test.dart';

class _Client {
  _Client({this.token = '', required this.api, String remembered = ''}) {
    options[kAccountApiServerOption] = remembered;
  }

  String token;
  String api;
  final options = <String, String>{};
  final signedOutAt = <String>[];

  /// The old server's answer to the sign-out, when it takes its time.
  Future<void>? answer;

  late final guard = AccountServerGuard(
    token: () => token,
    readOption: (key) => options[key] ?? '',
    writeOption: (key, value) async => options[key] = value,
    apiServer: () async => api,
    signOut: (api) async {
      signedOutAt.add(api);
      token = '';
      await answer;
    },
  );
}

void main() {
  test('a join to another server signs out at the old one', () async {
    final client = _Client(api: 'http://127.0.0.1:21121');
    client.token = 'old-token';
    await client.guard.remember();
    // The computer joins another server.
    client.api = 'https://desk.example.com/client-api';
    expect(await client.guard.check(), isTrue);
    expect(client.signedOutAt, ['http://127.0.0.1:21121']);
    expect(client.token, isEmpty);
    expect(client.options[kAccountApiServerOption], isEmpty);
    // Nothing is left to sign out.
    expect(await client.guard.check(), isFalse);
    expect(client.signedOutAt, hasLength(1));
  });

  test('the same server keeps the account', () async {
    final client = _Client(
        token: 't',
        api: 'https://desk.example.com/client-api',
        remembered: 'https://desk.example.com/client-api/');
    expect(await client.guard.check(), isFalse);
    expect(client.signedOutAt, isEmpty);
    expect(client.token, 't');
  });

  test('an account from before is taken to belong to the server of now',
      () async {
    final client = _Client(token: 't', api: 'http://10.0.0.5:21114');
    expect(await client.guard.check(), isFalse);
    expect(client.options[kAccountApiServerOption], 'http://10.0.0.5:21114');
    client.api = 'http://10.0.0.6:21114';
    expect(await client.guard.check(), isTrue);
    expect(client.signedOutAt, ['http://10.0.0.5:21114']);
  });

  test('a check during the sign-out waits for it', () async {
    final client = _Client(
        token: 't',
        api: 'https://desk.example.com/client-api',
        remembered: 'http://10.0.0.5:21114');
    final answer = Completer<void>();
    client.answer = answer.future;
    final first = client.guard.check();
    bool? second;
    final waiting = client.guard.check().then((out) => second = out);
    await pumpEventQueue();
    expect(client.signedOutAt, hasLength(1));
    expect(second, isNull);
    answer.complete();
    expect(await first, isTrue);
    await waiting;
    expect(second, isTrue);
    expect(client.signedOutAt, hasLength(1));
  });

  test('somebody who signs in during the sign-out stays signed in', () async {
    final client =
        _Client(token: 't', api: 'http://b', remembered: 'http://a');
    final answer = Completer<void>();
    client.answer = answer.future;
    final first = client.guard.check();
    final second = client.guard.check();
    await pumpEventQueue();
    client.token = 'new';
    await client.guard.remember();
    answer.complete();
    expect(await first, isTrue);
    expect(await second, isFalse);
    expect(client.token, 'new');
    expect(client.options[kAccountApiServerOption], 'http://b');
    expect(client.signedOutAt, ['http://a']);
  });

  test('a check during a keep still sees a server changed since', () async {
    final client = _Client(token: 't', api: 'http://a');
    // Remembers http://a; the computer joins http://b meanwhile.
    final first = client.guard.check();
    final second = client.guard.check();
    await Future<void>.microtask(() => client.api = 'http://b');
    expect(await first, isFalse);
    expect(await second, isTrue);
    expect(client.signedOutAt, ['http://a']);
  });

  test('without an account nothing happens', () async {
    final client = _Client(api: 'http://a', remembered: 'http://b');
    expect(await client.guard.check(), isFalse);
    expect(client.signedOutAt, isEmpty);
  });

  test('the rule', () {
    expect(accountServerStep(token: '', remembered: 'a', current: 'b'),
        AccountServerStep.keep);
    expect(accountServerStep(token: 't', remembered: '', current: 'b'),
        AccountServerStep.remember);
    expect(accountServerStep(token: 't', remembered: 'a/', current: 'a'),
        AccountServerStep.keep);
    expect(accountServerStep(token: 't', remembered: 'a', current: 'b'),
        AccountServerStep.signOut);
    expect(accountServerStep(token: 't', remembered: 'a', current: ''),
        AccountServerStep.signOut);
  });
}

// A request the Rust side couldn't send to the server (the server is down,
// no network) comes back with status 0 and the error in the body. Every
// such answer read "The server sent an answer NeoDesk can't read", in the
// address book, the Computers tab and the sign-in, because http.Response
// takes no status below 100.

import 'package:flutter_hbb/utils/http_service.dart';
import 'package:flutter_test/flutter_test.dart';

import 'harness.dart';

void main() {
  setUp(() => useLanguage('en'));

  test('a request that did not reach the server says so', () {
    const answer = '{"body":"reqwest::Error { kind: Request, url: '
        '\\"http://127.0.0.1:21121/api/ab/personal\\", source: Connect '
        'ConnectionRefused }","headers":{},"status_code":0}';
    expect(
        () => parseRustHttpResponse(answer),
        throwsA("NeoDesk couldn't reach the server. Check your internet "
            'connection and try again.'));
  });

  test('an answer of the server is read as before', () {
    final resp = parseRustHttpResponse(
        '{"body":"{\\"data\\":\\"{}\\"}","headers":{"content-type":"application/json"},"status_code":200}');
    expect(resp.statusCode, 200);
    expect(resp.body, '{"data":"{}"}');
    expect(resp.headers['content-type'], 'application/json');
    expect(parseRustHttpResponse('{"body":"","headers":{},"status_code":401}')
        .statusCode, 401);
  });

  test('something that is not an answer is named as such', () {
    expect(() => parseRustHttpResponse('not json'),
        throwsA(startsWith('The server sent an answer NeoDesk can')));
  });

  test('German', () {
    useLanguage('de');
    expect(() => parseRustHttpResponse('{"body":"x","headers":{},"status_code":0}'),
        throwsA(langTable('de')['nd-server-error-unreachable']));
  });

  test('a call to the server is known however its address is written', () {
    for (final (api, url, known) in [
      ('https://desk.example.com', 'https://desk.example.com/api/peers', true),
      ('https://Desk.Example.com', 'https://Desk.Example.com/api/peers', true),
      ('https://desk.example.com:443', 'https://desk.example.com:443/api/ab', true),
      ('http://10.0.0.5:21121/', 'http://10.0.0.5:21121/api/users', true),
      ('https://Desk.example.com/client-api',
        'https://Desk.example.com/client-api/api/peers', true),
      ('https://desk.example.com', 'http://desk.example.com/api/peers', false),
      ('https://desk.example.com', 'https://desk.example.com:8443/api/x', false),
      ('https://desk.example.com', 'https://desk.example.com.evil/api/x', false),
      ('https://desk.example.com', 'https://desk.example.com/logo.png', false),
      ('', 'https://desk.example.com/api/peers', false),
    ]) {
      expect(isApiCallTo(Uri.parse(url), api), known, reason: '$api $url');
    }
  });

  test('the token of the account goes to its own server only', () {
    const signedIn = {'Authorization': 'Bearer t'};
    final url = Uri.parse('https://b.example.com/api/peers');
    for (final (headers, account, sent) in [
      (signedIn, 'https://a.example.com', false),
      ({'authorization': 'Bearer t'}, 'https://a.example.com', false),
      (signedIn, 'https://B.example.com/', true),
      (signedIn, 'http://b.example.com', false),
      // None remembered: the sign-out at the old server is sent then
      (signedIn, '', true),
      ({'Authorization': 'Bearer '}, 'https://a.example.com', true),
      (<String, String>{}, 'https://a.example.com', true),
    ]) {
      expect(accountTokenMayGoTo(url, headers, account), sent,
          reason: '$account $headers');
    }
  });
}

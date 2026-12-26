import 'dart:async';
import 'dart:convert';
import 'package:flutter/foundation.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:http/http.dart' as http;
import '../models/account_server.dart';
import '../models/platform_model.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/nd/nd_window.dart' show tr;
export 'package:http/http.dart' show Response;

enum HttpMethod { get, post, put, delete }

/// The sentence for an answer of the server with the HTTP status
/// [statusCode] and no error text of its own. The Rust side reports a
/// request that didn't reach the server as status 0.
String httpErrorText(int statusCode) => statusCode == 0
    ? tr('nd-server-error-unreachable')
    : tr('nd-server-error-http', [statusCode]);

/// Whether [url] is a call to the API of the server at [apiServer], which
/// the Rust side seals. Compared parsed: [Uri] writes the host in lower case
/// and leaves the default port out, whatever the settings say.
bool isApiCallTo(Uri url, String apiServer) {
  final api = Uri.tryParse(apiServer.trim());
  if (api == null || api.host.isEmpty) return false;
  final prefix = api.path.replaceFirst(RegExp(r'/+$'), '');
  return url.scheme == api.scheme &&
      url.host == api.host &&
      url.port == api.port &&
      url.path.startsWith('$prefix/') &&
      url.path.substring(prefix.length).contains('/api/');
}

/// Whether a request to [url] with [headers] may go out while the account
/// belongs to the API server [accountServer] (empty: none is remembered):
/// its token goes to that server only.
bool accountTokenMayGoTo(
    Uri url, Map<String, String> headers, String accountServer) {
  final carriesToken = headers.entries.any((h) =>
      h.key.toLowerCase() == 'authorization' &&
      h.value.replaceFirst('Bearer', '').trim().isNotEmpty);
  return !carriesToken ||
      accountServer.trim().isEmpty ||
      isApiCallTo(url, accountServer);
}

class HttpService {
  Future<http.Response> sendRequest(
    Uri url,
    HttpMethod method, {
    Map<String, String>? headers,
    dynamic body,
  }) async {
    headers ??= {'Content-Type': 'application/json'};

    // Before anything is awaited: the caller just read the token. The
    // computer moved to another server, so the check signs out at the old one.
    if (!accountTokenMayGoTo(
        url, headers, bind.mainGetLocalOption(key: kAccountApiServerOption))) {
      unawaited(gFFI.userModel.accountServer.check());
      throw tr('nd-set-row-not-signed-in');
    }

    // Use Rust HTTP implementation for non-web platforms for consistency.
    var useFlutterHttp = (isWeb || kIsWeb);
    if (!useFlutterHttp) {
      final apiServer = await bind.mainGetApiServer();
      final isNeoDeskApi = isApiCallTo(url, apiServer);
      final enableFlutterHttpOnRust =
          mainGetLocalBoolOptionSync(kOptionEnableFlutterHttpOnRust);
      // Use flutter http if:
      // Not `enableFlutterHttpOnRust`, no proxy is set, and this is not a
      // NeoDesk API request requiring the native secure envelope.
      useFlutterHttp = !isNeoDeskApi &&
          !(enableFlutterHttpOnRust || await bind.mainGetProxyStatus());
    }

    if (useFlutterHttp) {
      return await _pollFlutterHttp(url, method, headers: headers, body: body);
    }

    String headersJson = jsonEncode(headers);
    String methodName = method.toString().split('.').last;
    await bind.mainHttpRequest(
        url: url.toString(),
        method: methodName.toLowerCase(),
        body: body,
        header: headersJson);

    var resJson = await _pollForResponse(url.toString());
    return parseRustHttpResponse(resJson);
  }

  // Bounds only the pure-Dart branch below, which the OS would otherwise
  // let hang forever (e.g. a black-holed TLS handshake), see #15700.
  // The Rust branch has its own 12s-per-attempt timeouts and must be
  // awaited to completion: a Dart-side timeout there would race the
  // URL-keyed ASYNC_HTTP_STATUS entry of the abandoned request.
  static const _requestTimeout = Duration(seconds: 30);

  Future<http.Response> _pollFlutterHttp(
    Uri url,
    HttpMethod method, {
    Map<String, String>? headers,
    dynamic body,
  }) async {
    final client = http.Client();
    try {
      var response = http.Response('', 400);

      switch (method) {
        case HttpMethod.get:
          response =
              await client.get(url, headers: headers).timeout(_requestTimeout);
          break;
        case HttpMethod.post:
          response = await client
              .post(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        case HttpMethod.put:
          response = await client
              .put(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        case HttpMethod.delete:
          response = await client
              .delete(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        default:
          throw Exception('Unsupported HTTP method');
      }

      return response;
    } finally {
      client.close();
    }
  }

  Future<String> _pollForResponse(String url) async {
    String? responseJson = " ";
    while (responseJson == " ") {
      responseJson = await bind.mainGetHttpStatus(url: url);
      if (responseJson == null) {
        throw tr('nd-server-error-unreachable');
      }
      if (responseJson == " ") {
        await Future.delayed(const Duration(milliseconds: 100));
      }
    }
    return responseJson!;
  }
}

/// The answer of a request the Rust side made, from its JSON. Status 0 is
/// a request that didn't reach the server (src/ui_interface.rs puts the
/// error in the body); it throws the sentence for that, since
/// http.Response takes no status below 100.
http.Response parseRustHttpResponse(String responseJson) {
  int statusCode = 0;
  String body = '';
  final Map<String, String> headers = {};
  try {
    var parsedJson = jsonDecode(responseJson);
    body = parsedJson['body'];
    for (var key in parsedJson['headers'].keys) {
      headers[key] = parsedJson['headers'][key];
    }
    statusCode = parsedJson['status_code'];
  } catch (e) {
    print('Failed to parse response\n$responseJson\nError:\n$e');
    throw tr('nd-server-error-bad-answer');
  }
  if (statusCode == 0) {
    debugPrint('The request did not reach the server: $body');
    throw httpErrorText(0);
  }
  try {
    return http.Response(body, statusCode, headers: headers);
  } catch (e) {
    print('Failed to parse response\n$responseJson\nError:\n$e');
    throw tr('nd-server-error-bad-answer');
  }
}

Future<http.Response> get(Uri url, {Map<String, String>? headers}) async {
  return await HttpService().sendRequest(url, HttpMethod.get, headers: headers);
}

Future<http.Response> post(Uri url,
    {Map<String, String>? headers, Object? body, Encoding? encoding}) async {
  return await HttpService()
      .sendRequest(url, HttpMethod.post, body: body, headers: headers);
}

Future<http.Response> put(Uri url,
    {Map<String, String>? headers, Object? body, Encoding? encoding}) async {
  return await HttpService()
      .sendRequest(url, HttpMethod.put, body: body, headers: headers);
}

Future<http.Response> delete(Uri url,
    {Map<String, String>? headers, Object? body, Encoding? encoding}) async {
  return await HttpService()
      .sendRequest(url, HttpMethod.delete, body: body, headers: headers);
}

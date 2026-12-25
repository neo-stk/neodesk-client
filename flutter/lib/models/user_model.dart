import 'dart:async';
import 'dart:convert';

import 'package:bot_toast/bot_toast.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/models/ab_model.dart';
import 'package:flutter_hbb/models/account_server.dart';
import 'package:flutter_hbb/models/server_sign_out.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../common/theme/nd_theme.dart';
import '../utils/http_service.dart' as http;
import 'model.dart';
import 'platform_model.dart';

bool refreshingUser = false;

typedef LoginOptions = ({
  bool password,
  List<dynamic> providers,
  String? reason,
});

class UserModel {
  final RxString userName = ''.obs;
  final RxString displayName = ''.obs;
  final RxString avatar = ''.obs;
  final RxBool isAdmin = false.obs;
  final RxString networkError = ''.obs;
  // True when networkError carries a server-reported error rather than a
  // connectivity failure; netWorkErrorWidget hides the network tip then.
  final RxBool networkErrorFromServer = false.obs;
  bool get isLogin => userName.isNotEmpty;
  String get displayNameOrUserName =>
      displayName.value.trim().isEmpty ? userName.value : displayName.value;
  String get accountLabelWithHandle {
    final username = userName.value.trim();
    if (username.isEmpty) {
      return '';
    }
    final preferred = displayName.value.trim();
    if (preferred.isEmpty || preferred == username) {
      return username;
    }
    return '$preferred (@$username)';
  }

  WeakReference<FFI> parent;

  /// The account's token goes to the API server it signed in on only
  /// (account_server.dart).
  late final accountServer = AccountServerGuard(
    token: () => bind.mainGetLocalOption(key: 'access_token'),
    readOption: (key) => bind.mainGetLocalOption(key: key),
    writeOption: (key, value) =>
        bind.mainSetLocalOption(key: key, value: value),
    apiServer: () => bind.mainGetApiServer(),
    signOut: _signOutAt,
  );

  /// The server ending the sign-in (a 401 for the token): Home shows a
  /// notice with Sign in.
  late final serverSignOut = ServerSignOut(
    token: () => bind.mainGetLocalOption(key: 'access_token'),
    signOut: () => reset(resetOther: true),
  );

  /// Signs out at [apiServer], the server the account belongs to, without
  /// the waiting dialog of logOut: the computer moved to another server.
  /// The account is forgotten first: requests read its token when they
  /// start, and the old server may take a while to answer.
  Future<void> _signOutAt(String apiServer) async {
    final headers = getHttpHeaders();
    headers['Content-Type'] = 'application/json';
    await reset(resetOther: true);
    try {
      await http
          .post(Uri.parse('$apiServer/api/logout'),
              body: jsonEncode({
                'id': await bind.mainGetMyId(),
                'uuid': await bind.mainGetUuid(),
              }),
              headers: headers)
          .timeout(const Duration(seconds: 2));
    } catch (e) {
      debugPrint('request /api/logout of the old server failed: $e');
    }
  }

  UserModel(this.parent) {
    userName.listen((p0) {
      // When user name becomes empty, show login button
      // When user name becomes non-empty:
      //  For _updateLocalUserInfo, network error will be set later
      //  For login success, should clear network error
      networkError.value = '';
    });
  }

  void refreshCurrentUser() async {
    if (bind.isDisableAccount()) return;
    networkError.value = '';
    networkErrorFromServer.value = false;
    if (await accountServer.check()) return;
    if (bind.mainGetLocalOption(key: 'access_token') == '') {
      await updateOtherModels();
      return;
    }
    _updateLocalUserInfo();
    final url = await bind.mainGetApiServer();
    final body = {
      'id': await bind.mainGetMyId(),
      'uuid': await bind.mainGetUuid()
    };
    if (refreshingUser) return;
    try {
      refreshingUser = true;
      final http.Response response;
      try {
        response = await http.post(Uri.parse('$url/api/currentUser'),
            headers: {'Content-Type': 'application/json', ...getHttpHeaders()},
            body: json.encode(body));
      } catch (e) {
        networkError.value = e.toString();
        rethrow;
      }
      refreshingUser = false;
      final status = response.statusCode;
      if (status == 401) {
        await serverSignOut.refused();
        return;
      }
      if (status == 400) {
        reset();
        return;
      }
      final data = json.decode(decode_http_response(response));
      final error = data['error'];
      if (error != null) {
        // The only failure known to come from the server itself, so the
        // check-your-network tip does not apply. Flag before the message is
        // set in the catch below so rebuilds read a consistent pair.
        networkErrorFromServer.value = true;
        throw error;
      }

      final user = UserPayload.fromJson(data);
      _parseAndUpdateUser(user);
    } catch (e) {
      debugPrint('Failed to refreshCurrentUser: $e');
      // Surface failures in the address book / group tabs, which offer a
      // retry. Anything not flagged above -- transport errors, non-JSON or
      // unexpected-schema bodies (e.g. a filter's block page) -- keeps the
      // check-your-network tip.
      if (networkError.value.isEmpty) {
        networkError.value = e.toString();
      }
    } finally {
      refreshingUser = false;
      await updateOtherModels();
    }
  }

  static Map<String, dynamic>? getLocalUserInfo() {
    final userInfo = bind.mainGetLocalOption(key: 'user_info');
    if (userInfo == '') {
      return null;
    }
    try {
      return json.decode(userInfo);
    } catch (e) {
      debugPrint('Failed to get local user info "$userInfo": $e');
    }
    return null;
  }

  _updateLocalUserInfo() {
    final userInfo = getLocalUserInfo();
    if (userInfo != null) {
      userName.value = (userInfo['name'] ?? '').toString();
      displayName.value = (userInfo['display_name'] ?? '').toString();
      avatar.value = (userInfo['avatar'] ?? '').toString();
    }
  }

  Future<void> reset({bool resetOther = false}) async {
    await bind.mainSetLocalOption(key: 'access_token', value: '');
    await bind.mainSetLocalOption(key: 'user_info', value: '');
    await bind.mainSetLocalOption(key: kAccountApiServerOption, value: '');
    if (resetOther) {
      await gFFI.abModel.reset();
      await gFFI.groupModel.reset();
    }
    userName.value = '';
    displayName.value = '';
    avatar.value = '';
  }

  _parseAndUpdateUser(UserPayload user) {
    serverSignOut.clear();
    userName.value = user.name;
    displayName.value = user.displayName;
    avatar.value = user.avatar;
    isAdmin.value = user.isAdmin;
    bind.mainSetLocalOption(key: 'user_info', value: jsonEncode(user));
    if (isWeb) {
      // ugly here, tmp solution
      bind.mainSetLocalOption(key: 'verifier', value: user.verifier ?? '');
    }
  }

  // update ab and group status
  static Future<void> updateOtherModels() async {
    if (!gFFI.userModel.isLogin) return;
    if (await gFFI.userModel.accountServer.check()) return;
    await Future.wait([
      gFFI.abModel.pullAb(force: ForcePullAb.listAndCurrent, quiet: false),
      gFFI.groupModel.pull()
    ]);
  }

  /// Signs out. [apiServer] is the server of before when the computer just
  /// moved to another one: the account is forgotten at once then.
  Future<void> logOut({String? apiServer}) async {
    if (apiServer != null) {
      serverSignOut.clear();
      final own = bind.mainGetLocalOption(key: kAccountApiServerOption);
      return _signOutAt(own.isEmpty ? apiServer : own);
    }
    final tag = gFFI.dialogManager.showLoading(translate('Waiting'));
    try {
      // At the account's own server
      if (await accountServer.check()) return;
      final url = await bind.mainGetApiServer();
      final authHeaders = getHttpHeaders();
      authHeaders['Content-Type'] = "application/json";
      await http
          .post(Uri.parse('$url/api/logout'),
              body: jsonEncode({
                'id': await bind.mainGetMyId(),
                'uuid': await bind.mainGetUuid(),
              }),
              headers: authHeaders)
          .timeout(Duration(seconds: 2));
    } catch (e) {
      debugPrint("request /api/logout failed: err=$e");
    } finally {
      await reset(resetOther: true);
      serverSignOut.clear();
      gFFI.dialogManager.dismissByTag(tag);
    }
  }

  /// throw [RequestException]
  Future<LoginResponse> login(LoginRequest loginRequest) async {
    final url = await bind.mainGetApiServer();
    final resp = await http.post(Uri.parse('$url/api/login'),
        body: jsonEncode(loginRequest.toJson()));

    final Map<String, dynamic> body;
    try {
      body = jsonDecode(decode_http_response(resp));
    } catch (e) {
      debugPrint("login: jsonDecode resp body failed: ${e.toString()}");
      if (resp.statusCode != 200) {
        BotToast.showText(
            contentColor: ndColors.danger,
            textStyle: toastTextStyle(ndColors.onDanger),
            text: http.httpErrorText(resp.statusCode));
      }
      rethrow;
    }
    if (resp.statusCode != 200) {
      throw RequestException(resp.statusCode, body['error'] ?? '');
    }
    if (body['error'] != null) {
      throw RequestException(0, body['error']);
    }

    return getLoginResponseFromAuthBody(body);
  }

  LoginResponse getLoginResponseFromAuthBody(Map<String, dynamic> body) {
    final LoginResponse loginResponse;
    try {
      loginResponse = LoginResponse.fromJson(body);
    } catch (e) {
      debugPrint("login: jsonDecode LoginResponse failed: ${e.toString()}");
      rethrow;
    }

    final isLogInDone = loginResponse.type == HttpType.kAuthResTypeToken &&
        loginResponse.access_token != null;
    if (isLogInDone && loginResponse.user != null) {
      _parseAndUpdateUser(loginResponse.user!);
    }
    if (isLogInDone) unawaited(accountServer.remember());

    return loginResponse;
  }

  /// Throws on network failures, non-success responses, and invalid response
  /// data. Without an API server, only the password form is available.
  static Future<LoginOptions> queryLoginOptions(String url) async {
    if (url.isEmpty) return (password: true, providers: const [], reason: null);
    final resp = await http.get(Uri.parse('$url/api/login-options'));
    const successStatusCodeStart = 200;
    const successStatusCodeEnd = 300;
    if (resp.statusCode < successStatusCodeStart ||
        resp.statusCode >= successStatusCodeEnd) {
      throw RequestException(
          resp.statusCode, resp.reasonPhrase ?? 'Request failed');
    }
    final data = jsonDecode(resp.body);
    if (data is Map &&
        data['reason'] == 'password_signin_off' &&
        data['methods'] is List &&
        (data['methods'] as List).isEmpty) {
      return (
        password: false,
        providers: const [],
        reason: 'password_signin_off',
      );
    }
    final ops = (data as List).cast<String>();
    final password = ops.contains('');
    for (final item in ops) {
      if (item.startsWith('common-oidc/')) {
        final providers = jsonDecode(item.substring('common-oidc/'.length));
        return (
          password: password,
          providers: providers as List<dynamic>,
          reason: null,
        );
      }
    }
    final providers = ops
        .where((item) => item.startsWith('oidc/'))
        .map((item) => {'name': item.substring('oidc/'.length)})
        .toList();
    return (password: password, providers: providers, reason: null);
  }
}

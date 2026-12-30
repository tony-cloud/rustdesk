import 'dart:async';
import 'dart:convert';

import 'package:bot_toast/bot_toast.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/desktop/managed_appearance.dart';
import 'package:flutter_hbb/models/ab_model.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../utils/http_service.dart' as http;
import 'model.dart';
import 'platform_model.dart';

bool refreshingUser = false;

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
  String? _webRefreshRevision;

  UserModel(this.parent) {
    userName.listen((p0) {
      // When user name becomes empty, show login button
      // When user name becomes non-empty:
      //  For _updateLocalUserInfo, network error will be set later
      //  For login success, should clear network error
      networkError.value = '';
    });
  }

  void refreshCurrentUser() {
    unawaited(http.runWebAccountOperation(_refreshCurrentUser));
  }

  Future<void> _refreshCurrentUser() async {
    if (bind.isDisableAccount() || !http.isCurrentWebAccount()) return;
    final revision = http.captureWebAccountRevision();
    networkError.value = '';
    networkErrorFromServer.value = false;
    final token = bind.mainGetLocalOption(key: 'access_token');
    if (token == '') {
      await updateOtherModels();
      return;
    }
    _updateLocalUserInfo();
    final url = await bind.mainGetApiServer();
    final body = {
      'id': await bind.mainGetMyId(),
      'uuid': await bind.mainGetUuid()
    };
    if (!http.isCurrentWebAccount()) return;
    if (revision == null) {
      if (refreshingUser) return;
      refreshingUser = true;
    } else {
      if (_webRefreshRevision == revision) return;
      _webRefreshRevision = revision;
    }
    try {
      final http.Response response;
      try {
        response = await http.post(Uri.parse('$url/api/currentUser'),
            headers: {
              'Content-Type': 'application/json',
              'Authorization': 'Bearer $token'
            },
            body: json.encode(body));
      } catch (e) {
        if (http.isCurrentWebAccount()) networkError.value = e.toString();
        rethrow;
      }
      if (revision == null) refreshingUser = false;
      if (!http.isCurrentWebAccount()) return;
      final status = response.statusCode;
      if (status == 401 || status == 400) {
        reset(resetOther: status == 401);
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
      if (!http.isCurrentWebAccount()) return;
      debugPrint('Failed to refreshCurrentUser: $e');
      // Surface failures in the address book / group tabs, which offer a
      // retry. Anything not flagged above -- transport errors, non-JSON or
      // unexpected-schema bodies (e.g. a filter's block page) -- keeps the
      // check-your-network tip.
      if (networkError.value.isEmpty) {
        networkError.value = e.toString();
      }
    } finally {
      if (revision == null) {
        refreshingUser = false;
        await updateOtherModels();
      } else if (_webRefreshRevision == revision) {
        _webRefreshRevision = null;
        if (http.isCurrentWebAccount()) await updateOtherModels();
      }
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
    if (!http.isCurrentWebAccount()) return;
    if (isWeb) {
      await bind.mainSetLocalOption(
          key: 'access_token',
          value: '',
          hint: http.webAccountOperationRevision() ??
              http.captureWebAccountRevision());
      return;
    }
    await bind.mainSetLocalOption(key: 'access_token', value: '');
    await _bindConnectionGeoAccount('', '');
    await bind.mainSetLocalOption(key: 'user_info', value: '');
    if (resetOther) {
      await gFFI.abModel.reset();
      await gFFI.groupModel.reset();
    }
    userName.value = '';
    displayName.value = '';
    avatar.value = '';
  }

  void retireWebAccount() {
    _webRefreshRevision = null;
    clearWebBranding();
    userName.value = '';
    displayName.value = '';
    avatar.value = '';
    isAdmin.value = false;
    networkError.value = '';
    networkErrorFromServer.value = false;
    gFFI.abModel.retireWebAccount();
    gFFI.groupModel.retireWebAccount();
  }

  bool publishWebLogin(LoginResponse response) {
    final token = response.access_token;
    if (token == null || bind.mainGetLocalOption(key: 'access_token') != token) {
      return false;
    }
    final user = response.user;
    if (user != null) _parseAndUpdateUser(user);
    return true;
  }

  _parseAndUpdateUser(UserPayload user) {
    if (!http.isCurrentWebAccount()) return;
    userName.value = user.name;
    displayName.value = user.displayName;
    avatar.value = user.avatar;
    isAdmin.value = user.isAdmin;
    final revision =
        http.webAccountOperationRevision() ?? http.captureWebAccountRevision();
    bind.mainSetLocalOption(
        key: 'user_info', value: jsonEncode(user), hint: revision);
    if (isWeb) {
      unawaited(refreshWebBranding(user.name));
      bind.mainSetLocalOption(
          key: 'verifier', value: user.verifier ?? '', hint: revision);
    }
  }

  // update ab and group status
  static Future<void> updateOtherModels() =>
      http.runWebAccountOperation(() async {
        if (!http.isCurrentWebAccount()) return;
        await Future.wait([
          gFFI.abModel.pullAb(force: ForcePullAb.listAndCurrent, quiet: false),
          gFFI.groupModel.pull()
        ]);
      });

  Future<void> logOut({String? apiServer}) =>
      http.runWebAccountOperation(() async {
        if (!http.isCurrentWebAccount()) return;
        final tag = gFFI.dialogManager.showLoading(translate('Waiting'));
        try {
          final url = apiServer ?? await bind.mainGetApiServer();
          if (!http.isCurrentWebAccount()) return;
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
          if (http.isCurrentWebAccount()) debugPrint("request /api/logout failed: err=$e");
        } finally {
          if (http.isCurrentWebAccount()) await reset(resetOther: true);
          gFFI.dialogManager.dismissByTag(tag);
        }
      });

  /// throw [RequestException]
  Future<LoginResponse> login(LoginRequest loginRequest,
      {String? accountRevision}) async {
    final url = await bind.mainGetApiServer();
    final resp = await http.post(Uri.parse('$url/api/login'),
        body: jsonEncode(loginRequest.toJson()),
        accountLogin: true,
        accountRevision: accountRevision);

    final Map<String, dynamic> body;
    try {
      body = jsonDecode(decode_http_response(resp));
    } catch (e) {
      debugPrint("login: jsonDecode resp body failed: ${e.toString()}");
      if (resp.statusCode != 200) {
        BotToast.showText(
            contentColor: Colors.red, text: 'HTTP ${resp.statusCode}');
      }
      rethrow;
    }
    if (resp.statusCode != 200) {
      throw RequestException(resp.statusCode, body['error'] ?? '');
    }
    if (body['error'] != null) {
      throw RequestException(0, body['error']);
    }

    final response = getLoginResponseFromAuthBody(body);
    final token = response.access_token;
    if (!isWeb &&
        response.type == HttpType.kAuthResTypeToken &&
        token != null &&
        token.isNotEmpty) {
      await _bindConnectionGeoAccount(url, token);
    }
    return response;
  }

  Future<void> _bindConnectionGeoAccount(String url, String token) async {
    try {
      await bind.mainSetCommon(
          key: 'bind-connection-geo-account', value: jsonEncode([url, token]));
    } catch (_) {
      debugPrint('Could not update the account for connection locations.');
    }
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
    if (!isWeb && isLogInDone && loginResponse.user != null) {
      _parseAndUpdateUser(loginResponse.user!);
    }

    return loginResponse;
  }

  /// Throws on network failures, non-success responses, and invalid response
  /// data. Returns an empty list when no API server is configured or a
  /// successful response contains no third-party login options.
  static Future<List<dynamic>> queryOidcLoginOptions() async {
    final url = await bind.mainGetApiServer();
    if (url.trim().isEmpty) return [];
    final resp = await http.get(Uri.parse('$url/api/login-options'));
    const successStatusCodeStart = 200;
    const successStatusCodeEnd = 300;
    if (resp.statusCode < successStatusCodeStart ||
        resp.statusCode >= successStatusCodeEnd) {
      throw RequestException(
          resp.statusCode, resp.reasonPhrase ?? 'Request failed');
    }
    final List<String> ops = [];
    for (final item in jsonDecode(resp.body)) {
      ops.add(item as String);
    }
    for (final item in ops) {
      if (item.startsWith('common-oidc/')) {
        return jsonDecode(item.substring('common-oidc/'.length));
      }
    }
    return ops
        .where((item) => item.startsWith('oidc/'))
        .map((item) => {'name': item.substring('oidc/'.length)})
        .toList();
  }
}

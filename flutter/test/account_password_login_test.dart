import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/common/widgets/dialog.dart';
import 'package:flutter_hbb/common/widgets/login.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  String hidePasswordLogin = '';
  String? authenticatedProvider;
  Future<String?>? loginOptionsResponse;
  String authResult = '';
  String apiServer = 'https://example.com';
  String? geoAccount;

  @override
  String mainGetCommonSync({required String key, dynamic hint}) =>
      key == 'integrated-server-hosts'
          ? '["example.com","managed.test","id.test","relay.test"]'
          : '';

  @override
  String translate(
          {required String name, required String locale, dynamic hint}) =>
      name.replaceAll('{', '').replaceAll('}', '');

  @override
  String mainGetBuildinOption({required String key, dynamic hint}) =>
      key == kOptionHideAccountPasswordLogin ? hidePasswordLogin : '';

  @override
  String mainGetLocalOption({required String key, dynamic hint}) =>
      key == kOptionEnableFlutterHttpOnRust ? 'Y' : '';

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<String> mainGetApiServer({dynamic hint}) async => apiServer;

  @override
  String mainGetLoginDeviceInfo({dynamic hint}) => '{}';

  @override
  Future<void> mainSetCommon(
      {required String key, required String value, dynamic hint}) async {
    if (key == 'bind-connection-geo-account') geoAccount = value;
  }

  @override
  Future<void> mainHttpRequest(
      {required String url,
      required String method,
      String? body,
      required String header,
      dynamic hint}) async {
    if (Uri.parse(url).path == '/api/login') {
      apiServer = 'https://other.test';
      return;
    }
    expectSync(Uri.parse(url).path, '/api/login-options');
  }

  @override
  Future<String?> mainGetHttpStatus({required String url, dynamic hint}) async {
    if (Uri.parse(url).path == '/api/login') {
      return jsonEncode({
        'body': '{"type":"access_token","access_token":"session"}',
        'headers': {},
        'status_code': 200,
      });
    }
    return await loginOptionsResponse ??
        jsonEncode(
            {'body': '["oidc/azure"]', 'headers': {}, 'status_code': 200});
  }

  @override
  Future<void> mainAccountAuth(
      {required String op, required bool rememberMe, dynamic hint}) async {
    authenticatedProvider = op;
  }

  @override
  Future<void> mainAccountAuthCancel({dynamic hint}) async {}

  @override
  Future<String> mainAccountAuthResult({dynamic hint}) async => authResult;
}

class _AuditBinding extends _Binding {
  String token = 'first';
  bool notes = false;
  String guid = '';
  String? result = 'audit-guid';
  int statusCode = 200;
  final requests = <Uri>[];
  String? authorization;

  @override
  String mainGetLocalOption({required String key, dynamic hint}) {
    if (key == kOptionAllowAskForNoteAtEndOfConnection && notes) return 'Y';
    return key == 'access_token' ? token : super.mainGetLocalOption(key: key);
  }

  @override
  Future<String> mainGetCommon({required String key, dynamic hint}) async =>
      key == 'connection-audit-bound-account'
          ? jsonEncode({'api': apiServer, 'token': token})
          : '';

  @override
  String sessionGetAuditServerSync(
          {required SessionID sessionId, required String typ, dynamic hint}) =>
      '$apiServer/api/audit/$typ';

  @override
  String sessionGetConnSessionId(
          {required SessionID sessionId, dynamic hint}) =>
      '18446744073709551615';

  @override
  String sessionGetAuditGuid({required SessionID sessionId, dynamic hint}) =>
      guid;

  @override
  Future<void> sessionSetAuditGuid(
      {required SessionID sessionId,
      required String guid,
      dynamic hint}) async {
    this.guid = guid;
  }

  @override
  Future<void> mainHttpRequest(
      {required String url,
      required String method,
      String? body,
      required String header,
      dynamic hint}) async {
    requests.add(Uri.parse(url));
    authorization = jsonDecode(header)['Authorization'];
  }

  @override
  Future<String?> mainGetHttpStatus(
          {required String url, dynamic hint}) async =>
      jsonEncode({
        'body': jsonEncode(result),
        'headers': {},
        'status_code': statusCode,
      });

  @override
  Future<void> mainLoadRecentPeers({dynamic hint}) async {}
  @override
  bool isSupportMultiUiSession({required String version, dynamic hint}) =>
      false;
  @override
  int peerGetSessionsCount(
          {required String id, required int connType, dynamic hint}) =>
      1;
  @override
  String mainGetInputSource({dynamic hint}) => '';
  @override
  Future<String?> sessionGetKeyboardMode(
          {required SessionID sessionId, dynamic hint}) async =>
      null;
  @override
  bool sessionIsKeyboardModeSupported(
          {required SessionID sessionId, required String mode, dynamic hint}) =>
      false;
  @override
  String? sessionGetUseAllMyDisplaysForTheRemoteSession(
          {required SessionID sessionId, dynamic hint}) =>
      null;
}

void main() {
  final binding = _Binding();

  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
  });

  Future<void> openSession(_AuditBinding audit, WidgetTester tester) async {
    platformFFI.setBindingForTesting(audit);
    gFFI.connType = ConnType.terminal;
    addTearDown(() {
      gFFI.ffiModel.clear();
      platformFFI.setBindingForTesting(binding);
      gFFI.connType = ConnType.defaultConn;
    });
    await gFFI.ffiModel.handlePeerInfo({
      'version': '1.4.0',
      'username': '',
      'hostname': '',
      'platform': kPeerPlatformAndroid,
      'current_display': '0',
    }, '123456789', false);
    await tester.pump();
  }

  testWidgets('a signed-in session is attributed with note prompts off',
      (tester) async {
    final audit = _AuditBinding();
    await openSession(audit, tester);
    final request = audit.requests.single;
    expect(request.path, '/api/audit/conn/active');
    expect(request.queryParameters, {
      'id': '123456789',
      'session_id': '18446744073709551615',
      'conn_type': '4',
    });
    expect(audit.authorization, 'Bearer first');
    expect(audit.guid, 'audit-guid');
    expect(allowAskForNoteAtEndOfConnection(gFFI, true), isFalse);
  });

  for (final (notes, moved) in [(false, false), (true, false), (false, true)]) {
    testWidgets('reconnect waits for a new audit row (notes $notes, moved $moved)',
        (tester) async {
      final audit = _AuditBinding()..notes = notes;
      await openSession(audit, tester);
      expect(audit.guid, 'audit-guid');

      final model = gFFI.ffiModel;
      if (moved) {
        model.clear();
        await model.handlePeerInfo(
            model.cachedPeerData.peerInfo, '123456789', true);
        await tester.pump();
        expect(audit.requests, hasLength(1));
      }
      audit.guid = '';
      await model.handlePeerInfo(
          model.cachedPeerData.peerInfo, '123456789', false);
      await tester.pump();
      expect(audit.guid, isEmpty);
      expect(allowAskForNoteAtEndOfConnection(gFFI, true), isFalse);

      audit.result = 'new-guid';
      await tester.pump(const Duration(seconds: 1));
      expect(audit.guid, 'new-guid');
      expect(audit.requests.map((url) => url.path),
          List.filled(3, '/api/audit/conn/active'));
    });
  }

  testWidgets('a delayed host audit survives a temporary server error',
      (tester) async {
    final audit = _AuditBinding()..result = null;
    await openSession(audit, tester);
    await tester.pump(const Duration(seconds: 10));
    audit.statusCode = 503;
    audit.result = 'error';
    await tester.pump(const Duration(seconds: 30));
    expect(audit.guid, isEmpty);
    audit.statusCode = 200;
    audit.result = 'delayed-guid';
    await tester.pump(const Duration(seconds: 2));
    expect(audit.guid, 'delayed-guid');
    expect(allowAskForNoteAtEndOfConnection(gFFI, true), isFalse);
  });

  testWidgets('an audit retry stops when another account signs in',
      (tester) async {
    final audit = _AuditBinding()..result = null;
    await openSession(audit, tester);
    expect(audit.requests, hasLength(1));
    audit.token = 'second';
    audit.result = 'another-guid';
    await tester.pump(const Duration(seconds: 1));
    expect(audit.requests, hasLength(1));
    expect(audit.guid, isEmpty);
  });

  testWidgets('only a live session with a local server ID can be attributed',
      (tester) async {
    final audit = _AuditBinding()..token = '';
    await openSession(audit, tester);
    audit.token = 'first';
    final model = gFFI.ffiModel;
    await model.handlePeerInfo(
        model.cachedPeerData.peerInfo, '123456789', true);
    for (final target in ['192.0.2.1', 'host:21118', '123456789@host?key=x']) {
      await model.handlePeerInfo(model.cachedPeerData.peerInfo, target, false);
    }
    for (final target in ['192.0.2.1/r', '123456789/r@host?key=x']) {
      await model.handlePeerInfo(model.cachedPeerData.peerInfo, target, false);
    }
    await tester.pump();
    expect(audit.requests, isEmpty);
    expect(audit.guid, isEmpty);
    for (final target in ['123456789/r', r'123456789\r']) {
      audit.guid = '';
      audit.result = 'guid-$target';
      await model.handlePeerInfo(model.cachedPeerData.peerInfo, target, false);
      await tester.pump();
      expect(audit.guid, audit.result);
      expect(audit.requests.last.queryParameters['id'], '123456789');
    }
  });

  test('connection locations use the API that issued the login token',
      () async {
    final issuer = binding.apiServer;
    addTearDown(() => binding.apiServer = issuer);
    for (final type in [
      HttpType.kAuthReqTypeAccount,
      HttpType.kAuthReqTypeEmailCode,
    ]) {
      binding.apiServer = issuer;
      binding.geoAccount = null;
      final response = await gFFI.userModel.login(LoginRequest(type: type));
      expect(response.access_token, 'session');
      expect(binding.geoAccount, jsonEncode([issuer, 'session']));
    }
  });

  Future<void> openLogin(WidgetTester tester) async {
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      theme: MyTheme.lightTheme,
      home: const Scaffold(),
    ));
    loginDialog();
    addTearDown(gFFI.dialogManager.dismissAll);
    await tester.pumpAndSettle();
  }

  for (final option in ['', 'N', 'Y']) {
    testWidgets('account password visibility with option "$option"',
        (tester) async {
      binding.hidePasswordLogin = option;
      binding.authenticatedProvider = null;
      await openLogin(tester);
      final hidden = option == 'Y';
      expect(find.byType(TextField), hidden ? findsNothing : findsNWidgets(2));
      expect(find.widgetWithText(ElevatedButton, 'Login'),
          hidden ? findsNothing : findsOneWidget);
      expect(find.text('or'), hidden ? findsNothing : findsOneWidget);
      expect(find.text('Continue with Microsoft'), findsOneWidget);
      final dialog =
          tester.widget<CustomAlertDialog>(find.byType(CustomAlertDialog));
      expect(dialog.onSubmit, hidden ? isNull : isNotNull);
      await tester.tap(find.text('Continue with Microsoft'));
      await tester.pump();
      expect(binding.authenticatedProvider, 'azure');
      gFFI.dialogManager.dismissAll();
      await tester.pumpAndSettle();
    });
  }

  testWidgets('login errors hide the built-in API but keep the failure reason',
      (tester) async {
    binding.loginOptionsResponse = Future.value(
        'Connection refused for url (https://example.com:8443/api/login-options)');
    addTearDown(() => binding.loginOptionsResponse = null);
    await openLogin(tester);
    expect(find.textContaining('Connection refused'), findsOneWidget);
    expect(find.textContaining('example.com'), findsNothing);
    expect(find.text('Retry'), findsOneWidget);
    gFFI.dialogManager.dismissAll();
    await tester.pumpAndSettle();
  });

  testWidgets('account refresh hides the built-in host but keeps a custom address',
      (tester) async {
    gFFI.userModel.networkError.value =
        "Failed host lookup: 'EXAMPLE.COM', uri=https://custom.example.com/api";
    addTearDown(() => gFFI.userModel.networkError.value = '');
    await tester.pumpWidget(
        MaterialApp(home: Scaffold(body: netWorkErrorWidget())));
    expect(find.textContaining('EXAMPLE.COM'), findsNothing);
    expect(find.textContaining('https://custom.example.com/api'), findsOneWidget);
  });

  testWidgets('account errors hide packaged hosts and leave manual URLs visible',
      (tester) async {
    gFFI.userModel.networkError.value =
        'Failed host lookup: id.test, relay.test:21117, '
        'https://managed.test/api, https://mine.test/api';
    addTearDown(() => gFFI.userModel.networkError.value = '');
    await tester.pumpWidget(
        MaterialApp(home: Scaffold(body: netWorkErrorWidget())));
    expect(find.textContaining('Failed host lookup'), findsOneWidget);
    expect(find.textContaining('https://mine.test/api'), findsOneWidget);
    for (final host in ['id.test', 'relay.test', 'managed.test']) {
      expect(find.textContaining(host), findsNothing);
    }
  });

  testWidgets('OIDC copies the original link without showing its built-in redirect',
      (tester) async {
    const link =
        'https://idp.test/?redirect_uri=https%253A%252F%252Fmanaged.test%252Fcallback';
    binding.authResult = jsonEncode({
      'state_msg': 'Waiting',
      'failed_msg': '',
      'url': link,
      'url_launched': true,
    });
    String? copied;
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
      if (call.method == 'Clipboard.setData') copied = call.arguments['text'];
      return null;
    });
    addTearDown(() {
      binding.authResult = '';
      messenger.setMockMethodCallHandler(SystemChannels.platform, null);
    });
    await openLogin(tester);
    await tester.tap(find.text('Continue with Microsoft'));
    await tester.pumpAndSettle();
    expect(find.textContaining('managed.test'), findsNothing);
    await tester.tap(find.text('Copy to clipboard'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 4));
    expect(copied, link);
    gFFI.dialogManager.dismissAll();
    await tester.pumpAndSettle();
  });

  testWidgets('OIDC-only login shows loading before an empty provider response',
      (tester) async {
    binding.hidePasswordLogin = 'Y';
    final response = Completer<String?>();
    binding.loginOptionsResponse = response.future;
    addTearDown(() async {
      binding.loginOptionsResponse = null;
      gFFI.dialogManager.dismissAll();
      await tester.pumpAndSettle();
    });
    await tester.pumpWidget(MaterialApp(
      navigatorKey: globalKey,
      home: const Scaffold(),
    ));
    loginDialog();
    final unavailable = find.text('username-login-disabled-oidc-unavailable');

    // Render the first frame before the zero-delay fetch timer runs.
    await tester.pump();
    expect(find.byType(LinearProgressIndicator), findsOneWidget);
    expect(unavailable, findsNothing);

    await tester.pump(const Duration(milliseconds: 100));
    expect(find.byType(LinearProgressIndicator), findsOneWidget);
    expect(unavailable, findsNothing);

    response.complete(
        jsonEncode({'body': '[]', 'headers': {}, 'status_code': 200}));
    await tester.pumpAndSettle();
    expect(find.byType(LinearProgressIndicator), findsNothing);
    expect(unavailable, findsOneWidget);
    expect(find.text('Retry'), findsNothing);
  });
}

import 'dart:async';
import 'dart:convert';

import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/common/shared_state.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/models/ab_model.dart';
import 'package:flutter_hbb/models/peer_model.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _Binding extends Fake implements RustdeskImpl {
  bool denied = false;
  String responseBody = '';
  bool denyAfterRequest = false;
  Completer<void>? proxyStarted;
  Completer<bool>? proxyResult;
  final requests = <({String method, Map<String, dynamic> body})>[];

  @override
  String translate({required String name, required String locale, dynamic hint}) => name;

  @override
  String mainGetBuildinOption({required String key, dynamic hint}) => '';

  @override
  String mainGetLocalOption({required String key, dynamic hint}) {
    if (key == kOptionEnableFlutterHttpOnRust) return 'N';
    return key == syncAbOption && !denied ? 'Y' : '';
  }

  @override
  String mainGetCommonSync({required String key, dynamic hint}) {
    expect(key, 'managed-recent-ab-sync-denied');
    return denied.toString();
  }

  @override
  String getLocalFlutterOption({required String k, dynamic hint}) => '';

  @override
  bool isDisableAb({dynamic hint}) => false;

  @override
  bool isDisableAccount({dynamic hint}) => false;

  @override
  bool isDisableGroupPanel({dynamic hint}) => false;

  @override
  Future<String> mainGetApiServer({dynamic hint}) async => 'https://example.com';

  @override
  Future<bool> mainGetProxyStatus({dynamic hint}) async {
    proxyStarted?.complete();
    proxyStarted = null;
    return await proxyResult?.future ?? true;
  }

  @override
  Future<void> mainHttpRequest({
    required String url,
    required String method,
    String? body,
    required String header,
    dynamic hint,
  }) async {
    if (method == 'get') return;
    requests.add((method: method, body: jsonDecode(body!) as Map<String, dynamic>));
    if (denyAfterRequest) denied = true;
  }

  @override
  Future<String?> mainGetHttpStatus({required String url, dynamic hint}) async =>
      jsonEncode({'body': responseBody, 'headers': {}, 'status_code': 200});

  @override
  Future<void> mainSaveAb({required String json, dynamic hint}) async {}
}

Peer _peer(String id, [String hash = '']) =>
    Peer.fromJson({'id': id, 'hash': hash});

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final binding = _Binding();
  setUpAll(() async {
    isTest = true;
    platformFFI.setBindingForTesting(binding);
    await initGlobalFFI();
    gFFI.userModel.userName.value = 'synthetic-account';
  });

  setUp(() {
    binding.denied = false;
    binding.responseBody = '';
    binding.denyAfterRequest = false;
    binding.proxyStarted = null;
    binding.proxyResult = null;
    binding.requests.clear();
  });

  test('legacy recent sync canceled during proxy lookup stages no hash', () async {
    final book = LegacyAb();
    binding.responseBody = 'null';
    await book.pullAbImpl();
    binding.responseBody = '';
    book.peers.add(_peer('test-peer'));
    book.pushError.value = 'existing error';
    binding.proxyStarted = Completer<void>();
    binding.proxyResult = Completer<bool>();
    final sync = book.syncFromRecent([
      _peer('test-peer', 'synthetic-update')..hostname = 'new-name',
    ]);
    await binding.proxyStarted!.future;
    binding.denied = true;
    binding.proxyResult!.complete(true);
    await sync;
    expect(binding.requests, isEmpty);
    expect(book.peers.single.hash, isEmpty);
    expect(book.pushError.value, 'existing error');

    binding.denied = false;
    await book.syncFromRecent([_peer('test-peer')]);
    expect(binding.requests, isEmpty);
    expect(book.pushError.value, 'existing error');

    binding.denied = true;
    expect(await book.pushAb(toastIfSucc: false, toastIfFail: false), isTrue);
    expect(book.pushError.value, isEmpty);
    final dispatched = binding.requests.single;
    expect(dispatched.method, 'post');
    final saved = jsonDecode(dispatched.body['data'])['peers'].single;
    expect(saved['hash'], anyOf(isNull, isEmpty));
  });

  test('personal recent sync rechecks before each update', () async {
    final book = Ab(AbProfile('synthetic-book', '', '', '', 0, null), true)
      ..peers.addAll([_peer('first'), _peer('second')]);
    binding.denyAfterRequest = true;
    await book.syncFromRecent([
      _peer('first', 'first-update')..hostname = 'first-name',
      _peer('second', 'second-update')..hostname = 'second-name',
    ]);
    expect(binding.requests.single.method, 'put');
    expect(binding.requests.single.body, {'id': 'first', 'hostname': 'first-name'});
    expect(book.peers.last.hash, isEmpty);
  });

  test('personal and shared additions send metadata only', () async {
    for (final personal in [true, false]) {
      final book = Ab(AbProfile('synthetic-book', '', '', '', 0, null), personal);
      expect(await book.addPeers([
        {'id': 'peer', 'alias': 'desk', 'hash': 'old', 'password': 'old'}
      ]), isNull);
      expect(binding.requests.single.body, {'id': 'peer', 'alias': 'desk'});
      binding.requests.clear();
    }
  });

  test('legacy sync cannot overwrite an existing saved credential', () async {
    final book = LegacyAb();
    binding.responseBody = jsonEncode({
      'data': jsonEncode({
        'peers': [{'id': 'peer', 'hash': 'old'}]
      })
    });
    expect(await book.pullAbImpl(), isTrue);
    await book.syncFromRecent([_peer('peer')..hostname = 'new']);
    expect(await book.pushAb(toastIfFail: false, toastIfSucc: false), isFalse);
    expect(binding.requests, isEmpty);
  });

  test('privacy event displays the acknowledged implementation', () async {
    const peerId = 'test-peer';
    PrivacyModeState.init(peerId);
    addTearDown(() => PrivacyModeState.delete(peerId));
    await gFFI.ffiModel.updatePrivacyMode(
        {'impl_key': 'acknowledged-implementation'}, gFFI.sessionId, peerId);
    expect(PrivacyModeState.find(peerId).value, 'acknowledged-implementation');
    await gFFI.ffiModel.updatePrivacyMode({'impl_key': ''}, gFFI.sessionId, peerId);
    expect(PrivacyModeState.find(peerId).value, isEmpty);
  });
}

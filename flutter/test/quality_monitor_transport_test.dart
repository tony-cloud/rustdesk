import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

final _sessionId = UuidValue('00000000-0000-0000-0000-000000000000');

class _FakeFFI implements FFI {
  @override
  UuidValue get sessionId => _sessionId;

  @override
  late final FfiModel ffiModel = FfiModel(WeakReference(this));

  @override
  late final QualityMonitorModel qualityMonitorModel =
      QualityMonitorModel(WeakReference(this));

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test('a new route replaces the old transport and address', () async {
    final ffi = _FakeFFI();
    final event = ffi.ffiModel.startEventListener(_sessionId, 'peer');
    final model = ffi.qualityMonitorModel;
    final routes = <String?>[];
    model.addListener(() => routes.add(model.transport));

    await event({
      'name': 'connection_ready',
      'direct': 'true',
      'stream_type': 'IPv6',
      'target_ip': '2001:db8::1',
    });
    expect(model.direct, isTrue);
    expect(model.targetIp, '2001:db8::1');
    final moved =
        CachedPeerData.fromString(ffi.ffiModel.cachedPeerData.toString());
    expect(moved?.targetIp, '2001:db8::1');

    await event({
      'name': 'connection_ready',
      'direct': 'false',
      'stream_type': 'Relay',
    });
    expect(model.direct, isFalse);
    expect(model.targetIp, isNull);

    ffi.ffiModel.clear();
    expect(model.direct, isNull);
    expect(routes, ['UDP/IPv6', 'TCP', null]);
  });

  test('only relayed WebRTC connections show TURN', () {
    final ffi = _FakeFFI();
    ffi.ffiModel.setConnectionType('peer', true, false, 'WebRTC/IPv6');
    expect(ffi.qualityMonitorModel.transport, 'WebRTC/IPv6 (TURN)');
    ffi.ffiModel.setConnectionType('peer', true, true, 'WebRTC');
    expect(ffi.qualityMonitorModel.transport, 'WebRTC');
  });

  test('quality status updates and clears codec hardware flags', () async {
    final ffi = _FakeFFI();
    final event = ffi.ffiModel.startEventListener(_sessionId, 'peer');
    final model = ffi.qualityMonitorModel;

    await event({
      'name': 'connection_ready',
      'direct': 'true',
      'stream_type': 'UDP',
    });
    await event({
      'name': 'update_quality_status',
      'codec_format': 'AV1',
      'codec_hw_decode': 'false',
      'codec_hw_encode': 'true',
    });
    expect(model.data.codecFormat, 'AV1');
    expect(model.data.codecHwDecode, isFalse);
    expect(model.data.codecHwEncode, isTrue);

    ffi.ffiModel.clear();
    expect(model.data.codecHwDecode, isNull);
    expect(model.data.codecHwEncode, isNull);
  });
}

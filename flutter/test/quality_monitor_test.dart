import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/quality_monitor_bar.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  const region = ValueKey('monitor');
  const ip = '2001:0db8:85a3:0000:0000:8a2e:0370:7334';

  Widget monitor(QualityMonitorStyle style,
      {double width = 760,
      double height = 400,
      bool direct = true,
      bool desktopToolbar = false,
      bool? codecHwDecode,
      bool? codecHwEncode}) {
    return MediaQuery(
      data: const MediaQueryData(padding: EdgeInsets.only(top: 24)),
      child: Directionality(
        textDirection: TextDirection.ltr,
        child: Align(
          alignment: Alignment.topLeft,
          child: SizedBox(
            width: width,
            height: height,
            child: QualityMonitorBar(
              style: style,
              translate: (key) => key,
              desktopToolbar: desktopToolbar,
              regionBuilder: (child) => SizedBox(key: region, child: child),
              transport: 'QUIC',
              direct: direct,
              targetIp: direct ? ip : null,
              speed: '100 kB/s',
              fps: '30',
              delay: '18',
              targetBitrate: '1200',
              codec: 'H264',
              codecHwDecode: codecHwDecode,
              codecHwEncode: codecHwEncode,
              chroma: '4:2:0',
            ),
          ),
        ),
      ),
    );
  }

  testWidgets('Long addresses and metrics fit a narrow safe area',
      (tester) async {
    for (final horizontal in [true, false]) {
      await tester.pumpWidget(monitor(
        QualityMonitorStyle(size: 150, horizontal: horizontal),
        width: 220,
        height: 180,
      ));
      expect(tester.takeException(), isNull);
      expect(find.text('QUIC · Direct'), findsOneWidget);
      for (final text in [
        'IP $ip',
        'Speed 100 kB/s',
        'FPS 30',
        'Delay 18 ms',
        'Target bitrate 1200 kb',
        'Codec H264',
        'Chroma 4:2:0',
      ]) {
        expect(find.text(text), findsOneWidget);
      }
      final bounds = tester.getRect(find.byKey(region));
      expect(bounds.top, closeTo(24, 0.01));
      expect(bounds.left, greaterThanOrEqualTo(9.99));
      expect(bounds.right, closeTo(210, 0.01));
      expect(bounds.bottom, lessThanOrEqualTo(170.01));
    }
  });

  testWidgets(
      'Size and offset move only the monitor, with no IP for an unknown relay',
      (tester) async {
    await tester.pumpWidget(
        monitor(QualityMonitorStyle(), direct: false, desktopToolbar: true));
    final panel = find.byKey(region);
    final original = tester.getRect(panel);
    expect(original.right, 750);
    expect(original.top, 24);
    expect(find.text('QUIC · Relay'), findsOneWidget);
    expect(find.textContaining('IP '), findsNothing);

    await tester.pumpWidget(
        monitor(QualityMonitorStyle(offset: 100, size: 150), direct: false));
    final enlarged = tester.getRect(panel);
    expect(enlarged.left, 10);
    expect(enlarged.height, greaterThan(original.height));

    await tester.pumpWidget(monitor(QualityMonitorStyle(offset: 50),
        direct: false, desktopToolbar: true));
    expect(tester.getRect(panel).top, 72);
    expect(tester.getRect(panel).center.dx, closeTo(380, 0.01));

    await tester.pumpWidget(monitor(QualityMonitorStyle(horizontal: true),
        direct: false, desktopToolbar: true));
    final horizontal = tester.getRect(panel);
    expect(horizontal.top, 72);
    expect(horizontal.height, lessThan(original.height));
    expect(horizontal.width, greaterThan(original.width));
  });

  testWidgets('Both layouts use saved offsets from the right and top',
      (tester) async {
    for (final horizontal in ['Y', 'N']) {
      final values = {
        QualityMonitorStyle.horizontalKey: horizontal,
        QualityMonitorStyle.sizeKey: '50',
        QualityMonitorStyle.offsetKey: '25',
        QualityMonitorStyle.verticalOffsetKey: '50',
      };
      Future<Rect> position() async {
        final style = QualityMonitorStyle.read((key) => values[key] ?? '');
        await tester.pumpWidget(monitor(style, desktopToolbar: true));
        return tester.getRect(find.byKey(region));
      }

      final middle = await position();
      expect(middle.right, closeTo(750 - (740 - middle.width) / 4, 0.01));
      expect(middle.center.dy, closeTo((72 + 390) / 2, 0.01));
      values[QualityMonitorStyle.verticalOffsetKey] = '100';
      final bottom = await position();
      expect(bottom.bottom, closeTo(390, 0.01));
      expect(bottom.right, middle.right);
    }
  });

  testWidgets('Background and text opacity default and save independently',
      (tester) async {
    final values = <String, String>{};
    Future<void> check(int background, int text) async {
      final style = QualityMonitorStyle.read((key) => values[key] ?? '');
      await tester.pumpWidget(monitor(style));
      final panel = tester.widget<DecoratedBox>(find.byType(DecoratedBox));
      expect((panel.decoration as BoxDecoration).color,
          const Color(0xff0b1220).withAlpha(background));
      final route = tester.widget<Text>(find.text('QUIC · Direct'));
      expect(route.style!.color, const Color(0xff86efcf).withAlpha(text));
      final speed = tester.widget<Text>(find.text('Speed 100 kB/s'));
      final label = speed.textSpan! as TextSpan;
      expect(label.style!.color, const Color(0xffcbd5e1).withAlpha(text));
      expect(label.children!.single.style!.color, Colors.white.withAlpha(text));
    }

    await check(64, 128);
    values[QualityMonitorStyle.opacityKey] = '60';
    await check(153, 128);
    values[QualityMonitorStyle.textOpacityKey] = '80';
    await check(153, 204);
  });

  test('Saved settings stay within control bounds', () {
    final values = {
      QualityMonitorStyle.sizeKey: '999',
      QualityMonitorStyle.opacityKey: 'bad',
      QualityMonitorStyle.textOpacityKey: '120',
      QualityMonitorStyle.offsetKey: '-10',
      QualityMonitorStyle.verticalOffsetKey: '110',
      QualityMonitorStyle.horizontalKey: 'Y',
    };
    final style = QualityMonitorStyle.read((key) => values[key] ?? '');
    expect(style.size, 150);
    expect(style.opacity, 25);
    expect(style.textOpacity, 100);
    expect(style.offset, 0);
    expect(style.verticalOffset, 100);
    expect(style.horizontal, isTrue);
    for (final size in [15, 20, 25]) {
      values[QualityMonitorStyle.sizeKey] = '$size';
      final saved = QualityMonitorStyle.read((key) => values[key] ?? '');
      expect(saved.size, size < 20 ? 20 : size);
    }
  });

  testWidgets('Codec color reflects hardware green and software red',
      (tester) async {
    final style = QualityMonitorStyle(textOpacity: 100);
    await tester.pumpWidget(monitor(style, codecHwDecode: true));
    var codec = tester.widget<Text>(find.text('Codec H264'));
    var span = codec.textSpan! as TextSpan;
    expect(span.children!.length, 1);
    expect(span.children![0].style!.color, QualityMonitorBar.hardwareColor);

    await tester.pumpWidget(monitor(style, codecHwDecode: false));
    codec = tester.widget<Text>(find.text('Codec H264'));
    span = codec.textSpan! as TextSpan;
    expect(span.children![0].style!.color, QualityMonitorBar.softwareColor);

    await tester.pumpWidget(
        monitor(style, codecHwDecode: false, codecHwEncode: true));
    codec = tester.widget<Text>(find.text('Codec H264 Enc/Dec'));
    span = codec.textSpan! as TextSpan;
    expect(span.children![0].style!.color, QualityMonitorBar.softwareColor);
    expect(span.children![2].style!.color, QualityMonitorBar.hardwareColor);
    expect(span.children![4].style!.color, QualityMonitorBar.softwareColor);
  });
}

import 'package:flutter/material.dart';

class QualityMonitorStyle {
  static const opacityKey = 'quality-monitor-opacity';
  static const textOpacityKey = 'quality-monitor-text-opacity';
  static const sizeKey = 'quality-monitor-size';
  static const offsetKey = 'quality-monitor-offset';
  static const verticalOffsetKey = 'quality-monitor-vertical-offset';
  static const horizontalKey = 'quality-monitor-horizontal';

  int opacity;
  int textOpacity;
  int size;
  int offset;
  int verticalOffset;
  bool horizontal;

  QualityMonitorStyle({
    this.opacity = 25,
    this.textOpacity = 50,
    this.size = 100,
    this.offset = 0,
    this.verticalOffset = 0,
    this.horizontal = false,
  });

  factory QualityMonitorStyle.read(String Function(String) read) {
    final style = QualityMonitorStyle();
    int percent(String key, int fallback, int min, int max) =>
        (int.tryParse(read(key)) ?? fallback).clamp(min, max).toInt();
    style.opacity = percent(opacityKey, style.opacity, 0, 100);
    style.textOpacity = percent(textOpacityKey, style.textOpacity, 0, 100);
    style.size = percent(sizeKey, style.size, 20, 150);
    style.offset = percent(offsetKey, style.offset, 0, 100);
    style.verticalOffset =
        percent(verticalOffsetKey, style.verticalOffset, 0, 100);
    style.horizontal = read(horizontalKey) == 'Y';
    return style;
  }
}

class QualityMonitorBar extends StatelessWidget {
  static const hardwareColor = Color(0xff4ade80);
  static const softwareColor = Color(0xfff87171);

  const QualityMonitorBar({
    super.key,
    required this.style,
    required this.translate,
    this.desktopToolbar = false,
    this.regionBuilder,
    this.transport,
    this.direct,
    this.targetIp,
    this.speed,
    this.fps,
    this.delay,
    this.targetBitrate,
    this.codec,
    this.codecHwDecode,
    this.codecHwEncode,
    this.chroma,
  });

  final QualityMonitorStyle style;
  final String Function(String) translate;
  final bool desktopToolbar;
  final Widget Function(Widget)? regionBuilder;
  final String? transport,
      targetIp,
      speed,
      fps,
      delay,
      targetBitrate,
      codec,
      chroma;
  final bool? direct, codecHwDecode, codecHwEncode;

  @override
  Widget build(BuildContext context) {
    final scale = style.size / 100;
    final textAlpha = (255 * style.textOpacity / 100).round();
    final valueStyle = TextStyle(
      color: Colors.white.withAlpha(textAlpha),
      fontSize: 12 * scale,
      height: 1.25,
      fontWeight: FontWeight.w600,
      fontFeatures: const [FontFeature.tabularFigures()],
    );
    final labelStyle = valueStyle.copyWith(
      fontSize: 11 * scale,
      color: const Color(0xffcbd5e1).withAlpha(textAlpha),
      fontWeight: FontWeight.w400,
    );

    TextStyle accelStyle(bool? hardware) => hardware == null
        ? valueStyle
        : valueStyle.copyWith(
            color: (hardware ? hardwareColor : softwareColor)
                .withAlpha(textAlpha),
          );

    Widget metric(String label, String? value) => Text.rich(
          TextSpan(text: '$label ', style: labelStyle, children: [
            TextSpan(text: value ?? '-', style: valueStyle),
          ]),
        );

    Widget codecMetric() => Text.rich(
          TextSpan(text: '${translate('Codec')} ', style: labelStyle, children: [
            TextSpan(
              text: codec ?? '-',
              style: codec == null ? valueStyle : accelStyle(codecHwDecode),
            ),
            if (codec != null && codecHwEncode != null) ...[
              TextSpan(text: ' ', style: labelStyle),
              TextSpan(text: 'Enc', style: accelStyle(codecHwEncode)),
              if (codecHwDecode != null) ...[
                TextSpan(text: '/', style: labelStyle),
                TextSpan(text: 'Dec', style: accelStyle(codecHwDecode)),
              ],
            ],
          ]),
        );

    final path = [
      if (transport != null) transport!,
      if (direct != null) translate(direct! ? 'Direct' : 'Relay'),
    ].join(' · ');
    final idle = (fps ?? '').replaceAll(' ', '').replaceAll('0', '').isEmpty;
    final items = [
      if (path.isNotEmpty)
        Text(path,
            style: valueStyle.copyWith(
                color: const Color(0xff86efcf).withAlpha(textAlpha))),
      if (targetIp != null) metric('IP', targetIp),
      metric(translate('Speed'), speed),
      metric('FPS', fps),
      metric(
          translate('Delay'), delay == null ? null : '${idle ? 0 : delay} ms'),
      metric(translate('Target bitrate'),
          targetBitrate == null ? null : '$targetBitrate kb'),
      codecMetric(),
      metric(translate('Chroma'), chroma),
    ];
    final panel = DecoratedBox(
      decoration: BoxDecoration(
        color: const Color(0xff0b1220)
            .withAlpha((255 * style.opacity / 100).round()),
        borderRadius: BorderRadius.circular(7 * scale),
      ),
      child: Padding(
        padding:
            EdgeInsets.symmetric(horizontal: 9 * scale, vertical: 6 * scale),
        child: style.horizontal
            ? Wrap(spacing: 12 * scale, runSpacing: 3 * scale, children: items)
            : Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                children: items,
              ),
      ),
    );
    // The expanded desktop toolbar and its handle occupy 46 + 22 pixels.
    final clearToolbar = desktopToolbar &&
        (style.horizontal || (style.offset > 0 && style.offset < 100));
    return SafeArea(
      minimum: EdgeInsets.fromLTRB(10, clearToolbar ? 72 : 10, 10, 10),
      child: LayoutBuilder(builder: (context, constraints) {
        // Limit line length before scaling down for unusually short windows.
        final width = style.horizontal
            ? constraints.maxWidth
            : constraints.loosen().constrainWidth(184 * scale);
        return Align(
          alignment:
              Alignment(1 - style.offset / 50, style.verticalOffset / 50 - 1),
          child: FittedBox(
            fit: BoxFit.scaleDown,
            child: ConstrainedBox(
              constraints: BoxConstraints(maxWidth: width),
              child: regionBuilder?.call(panel) ?? panel,
            ),
          ),
        );
      }),
    );
  }
}

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/models/platform_model.dart';

import 'quality_monitor_bar.dart';

QualityMonitorStyle readQualityMonitorStyle() =>
    QualityMonitorStyle.read((key) => bind.mainGetLocalOption(key: key));

class QualityMonitorSettings extends StatelessWidget {
  const QualityMonitorSettings({super.key});

  Future<void> _save(String key, String value) async {
    await bind.mainSetLocalOption(key: key, value: value);
    if (isDesktop) {
      await reloadAllWindows();
    } else if (isWeb) {
      reloadCurrentWindow();
    }
  }

  @override
  Widget build(BuildContext context) {
    final style = readQualityMonitorStyle();
    return StatefulBuilder(builder: (context, setState) {
      Widget slider(
          String title, String key, int value, ValueChanged<int> update,
          {int min = 0, int max = 100}) {
        final enabled = !isOptionFixed(key);
        return Column(children: [
          Row(children: [
            Expanded(child: Text(translate(title))),
            Text('$value%'),
          ]),
          Directionality(
            textDirection: key == QualityMonitorStyle.offsetKey
                ? TextDirection.rtl
                : Directionality.of(context),
            child: Slider(
              min: min.toDouble(),
              max: max.toDouble(),
              divisions: (max - min) ~/ 5,
              value: value.toDouble(),
              onChanged:
                  enabled ? (v) => setState(() => update(v.round())) : null,
              onChangeEnd:
                  enabled ? (v) => _save(key, v.round().toString()) : null,
            ),
          ),
        ]);
      }

      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SwitchListTile(
            contentPadding: EdgeInsets.zero,
            title: Text(translate('Horizontal layout')),
            value: style.horizontal,
            onChanged: isOptionFixed(QualityMonitorStyle.horizontalKey)
                ? null
                : (horizontal) {
                    setState(() => style.horizontal = horizontal);
                    _save(QualityMonitorStyle.horizontalKey,
                        horizontal ? 'Y' : 'N');
                  },
          ),
          slider('Background opacity', QualityMonitorStyle.opacityKey,
              style.opacity, (v) => style.opacity = v),
          slider('Text opacity', QualityMonitorStyle.textOpacityKey,
              style.textOpacity, (v) => style.textOpacity = v),
          slider('Size', QualityMonitorStyle.sizeKey, style.size,
              (v) => style.size = v,
              min: 20, max: 150),
          slider('Horizontal offset from right', QualityMonitorStyle.offsetKey,
              style.offset, (v) => style.offset = v),
          slider('Vertical offset from top',
              QualityMonitorStyle.verticalOffsetKey, style.verticalOffset,
              (v) => style.verticalOffset = v),
          Text(translate('Preview'),
              style: Theme.of(context).textTheme.bodySmall),
          Container(
            height: 260,
            color: const Color(0xff64748b),
            child: QualityMonitorBar(
              style: style,
              translate: translate,
              transport: 'UDP',
              direct: true,
              targetIp: '192.0.2.1',
              speed: '128 kB/s',
              fps: '30',
              delay: '24',
              targetBitrate: '1200',
              codec: 'H264',
              codecHwDecode: true,
              codecHwEncode: true,
              chroma: '4:2:0',
            ),
          ),
        ],
      );
    });
  }
}

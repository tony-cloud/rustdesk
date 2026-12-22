import 'package:flex_color_picker/flex_color_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/desktop/widgets/managed_branding.dart';
import 'package:flutter_hbb/models/platform_model.dart';
import 'package:flutter_hbb/utils/http_service.dart' as http;

ManagedBranding _load(String raw) => ManagedBranding.load(
    raw, appName, (key) => bind.mainGetLocalOption(key: key),
    webScope: _webScope);

String? _webScope = isWeb ? '' : null;
String _raw = isWeb ? '{}' : bind.mainGetCommonSync(key: 'managed-branding');
final desktopBranding = ValueNotifier(_load(_raw));

void clearWebBranding() {
  if (_webScope == '') return;
  _webScope = '';
  _raw = '{}';
  desktopBranding.value = _load(_raw);
}

Future<void> refreshWebBranding(String name) =>
    http.runWebAccountOperation(() async {
      if (!http.isCurrentWebAccount()) return;
      if (name.isEmpty) {
        clearWebBranding();
        return;
      }
      try {
        final api = await bind.mainGetApiServer();
        if (!http.isCurrentWebAccount()) return;
        final scope = ManagedBranding.webAccountScope(api, name);
        if (scope != _webScope) clearWebBranding();
        if (scope.isEmpty) return;
        final response = await http.get(Uri.parse('$api/api/branding'),
            headers: getHttpHeaders());
        if (!http.isCurrentWebAccount()) return;
        if (response.statusCode == 401 || response.statusCode == 403) {
          clearWebBranding();
          return;
        }
        if (response.statusCode != 200 && response.statusCode != 404) return;
        final raw =
            response.statusCode == 200 ? decode_http_response(response) : '{}';
        if (_webScope == scope && _raw == raw) return;
        _webScope = scope;
        _raw = raw;
        desktopBranding.value = _load(raw);
      } catch (_) {
        // Branding is optional and must not interrupt account startup.
      }
    });

void refreshDesktopBranding() {
  final raw = bind.mainGetCommonSync(key: 'managed-branding');
  if (raw == _raw) return;
  _raw = raw;
  desktopBranding.value = _load(raw);
}

Future<void> _save(ManagedBranding branding, Color? color) async {
  final key = branding.preferenceKey;
  if (key.isEmpty || desktopBranding.value.preferenceKey != key) return;
  await bind.mainSetLocalOption(
      key: key, value: color == null ? '' : ManagedBranding.hex(color));
  desktopBranding.value = _load(_raw);
}

class DesktopColorSetting extends StatelessWidget {
  const DesktopColorSetting({super.key});

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder(
      valueListenable: desktopBranding,
      builder: (context, branding, _) => branding.preferenceKey.isEmpty
          ? const SizedBox.shrink()
          : Wrap(
              crossAxisAlignment: WrapCrossAlignment.center,
              spacing: 8,
              children: [
                Text(translate('Primary Color')),
                ElevatedButton(
                  onPressed: () async {
                    final selected = await showColorPickerDialog(
                      context,
                      branding.accent,
                      pickersEnabled: const {
                        ColorPickerType.accent: false,
                        ColorPickerType.wheel: true,
                      },
                      pickerTypeLabels: {
                        ColorPickerType.primary: translate('Primary Color'),
                        ColorPickerType.wheel: translate('HSV Color'),
                      },
                      actionButtons: ColorPickerActionButtons(
                        dialogOkButtonLabel: translate('OK'),
                        dialogCancelButtonLabel: translate('Cancel'),
                      ),
                      showColorCode: true,
                    );
                    if (context.mounted && selected != branding.accent) {
                      await _save(branding, selected);
                    }
                  },
                  child: Text(ManagedBranding.hex(branding.accent)),
                ),
                TextButton(
                  onPressed:
                      branding.hasOverride ? () => _save(branding, null) : null,
                  child: Text(translate('Reset to defaults')),
                ),
              ],
            ),
    );
  }
}

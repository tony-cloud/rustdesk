import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/generated_bridge.dart';
import 'package:flutter_hbb/mobile/widgets/dialog.dart';
import 'package:flutter_hbb/models/platform_model.dart';

class _ServerBinding extends Fake implements RustdeskImpl {
  final options = {
    'custom-rendezvous-server': 'mine.example',
    'relay-server': 'built-in.example',
    'api-server': 'http://managed.example',
  };

  @override
  Future<String> mainGetOptions({dynamic hint}) async =>
      '{"custom-rendezvous-server":"mine.example"}';

  @override
  Future<String> mainGetApiServer({dynamic hint}) async =>
      options['api-server']!;

  @override
  bool mainIsOptionFixed({required String key, dynamic hint}) =>
      key == 'api-server';

  @override
  Future<void> mainSetOption(
      {required String key, required String value, dynamic hint}) async {
    options[key] = value;
  }
}

void main() {
  test('saving can clear a manual ID and change the key but keeps fixed HTTP',
      () async {
    final binding = _ServerBinding();
    platformFFI.setBindingForTesting(binding);
    final fields = List.generate(4, (_) => TextEditingController());
    addTearDown(() {
      for (final field in fields) {
        field.dispose();
      }
    });
    await setServerConfig(fields, null,
        ServerConfig(apiServer: 'https://other.example', key: 'public-key'));
    expect(binding.options['custom-rendezvous-server'], '');
    expect(binding.options['relay-server'], 'built-in.example');
    expect(binding.options['api-server'], 'http://managed.example');
    expect(fields[2].text, isEmpty);
    expect(binding.options['key'], 'public-key');
  });

  testWidgets('server settings text fields preserve literal input',
      (tester) async {
    final controller = TextEditingController(text: 'AbCdR1c1E=');
    addTearDown(controller.dispose);

    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: serverSettingsTextFormField(
          label: 'Key',
          controller: controller,
          errorMsg: '',
          autofocus: true,
        ),
      ),
    ));

    final textField = tester.widget<TextField>(find.byType(TextField));

    expect(textField.controller, controller);
    expect(textField.autofocus, isTrue);
    expect(textField.keyboardType, TextInputType.visiblePassword);
    expect(textField.textCapitalization, TextCapitalization.none);
    expect(textField.autocorrect, isFalse);
    expect(textField.enableSuggestions, isFalse);
    expect(textField.smartDashesType, SmartDashesType.disabled);
    expect(textField.smartQuotesType, SmartQuotesType.disabled);
    expect(textField.enableIMEPersonalizedLearning, isFalse);
    expect(
      textField.spellCheckConfiguration,
      const SpellCheckConfiguration.disabled(),
    );
  });
}

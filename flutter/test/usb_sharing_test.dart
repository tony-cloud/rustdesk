import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/widgets/usb_sharing.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  final device = {
    'id': 9223372036854775806,
    'generation': 3,
    'label': 'USB device',
    'port': '1-2.3',
    'vid': 0x1234,
    'pid': 0x100,
    'warnings': 0,
    'local': true,
    'state': 'local',
  };

  Future<void> mount(WidgetTester tester, Map<String, dynamic> status,
      {void Function(Map<String, dynamic>)? action}) async {
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: UsbSharingButton(
          translate: (s) => s,
          builder: (open, incoming) => TextButton(
              onPressed: open, child: Text(incoming ? 'Offer' : 'USB')),
          request: (request) async {
            final command = jsonDecode(request) as Map<String, dynamic>;
            if (!['status', 'list'].contains(command['op']) ||
                command.containsKey('session')) {
              action?.call(command);
            }
            return jsonEncode({
              'available': true,
              'session': 'login-1',
              'peer': 'alice',
              ...status,
            });
          },
        ),
      ),
    ));
    await tester.pumpAndSettle();
  }

  testWidgets('USB stays hidden when the session is unavailable',
      (tester) async {
    await mount(tester, {'available': false, 'unsupported': true});
    expect(find.byType(TextButton), findsNothing);
  });

  testWidgets('a failed USB session shows the reason and reconnect advice',
      (tester) async {
    await mount(tester, {
      'available': false,
      'session': '',
      'failed': true,
      'error': 'USB heartbeat timed out',
    });
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(find.text('USB heartbeat timed out'), findsOneWidget);
    expect(find.text('Reconnect the remote desktop to try USB sharing again.'),
        findsOneWidget);
    final refresh = find.widgetWithIcon(IconButton, Icons.refresh);
    expect(tester.widget<IconButton>(refresh).onPressed, isNull);
    expect(find.text('Share'), findsNothing);
  });

  testWidgets('receive-only USB explains where to share and can clear errors',
      (tester) async {
    final status = <String, dynamic>{
      'export': false,
      'import': true,
      'error': 'USB share declined',
    };
    await mount(tester, status, action: (command) {
      expect(command, {'op': 'list', 'session': 'login-1'});
      status['error'] = '';
    });
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(find.text('USB share declined'), findsOneWidget);
    await tester.tap(find.text('Clear'));
    await tester.pumpAndSettle();
    expect(find.text('USB share declined'), findsNothing);
    expect(find.text('Clear'), findsNothing);
    expect(find.byIcon(Icons.refresh), findsNothing);
    expect(find.text('No USB devices available'), findsNothing);
    expect(
        find.text(
            'To use a USB device here, share it from the other computer.'),
        findsOneWidget);
  });

  testWidgets('export-only USB keeps local sharing and refresh available',
      (tester) async {
    final commands = <Map<String, dynamic>>[];
    await mount(
        tester,
        {
          'export': true,
          'import': false,
          'devices': [device],
        },
        action: commands.add);
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(
        find.text(
            'This computer can share USB devices but cannot receive them.'),
        findsOneWidget);
    await tester.tap(find.byIcon(Icons.refresh));
    await tester.pumpAndSettle();
    expect(commands.single, {'op': 'list', 'session': 'login-1'});
    expect(find.text('Share'), findsOneWidget);
  });

  testWidgets('one Share click waits for the device to connect and detach',
      (tester) async {
    final commands = <Map<String, dynamic>>[];
    final row = {...device};
    final status = <String, dynamic>{
      'error': '',
      'devices': [row],
    };
    await mount(tester, status, action: (command) {
      commands.add(command);
      row['state'] = command['op'] == 'share' ? 'pending' : 'local';
    });
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    expect(commands.single, {
      'op': 'share',
      'session': 'login-1',
      'id': device['id'],
      'generation': 3,
      'warnings': 0,
    });
    expect(find.text('Waiting'), findsOneWidget);
    expect(find.text('Connected'), findsNothing);
    row['state'] = 'active';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('Connected'), findsOneWidget);
    await tester.tap(find.text('Detach'));
    await tester.pumpAndSettle();
    expect(commands.last, {
      'op': 'detach',
      'session': 'login-1',
      'id': device['id'],
      'generation': 3,
    });
    expect(find.text('Share'), findsOneWidget);
    expect(find.text('Connected'), findsNothing);
  });

  for (final advanced in [false, true]) {
    testWidgets(
        advanced
            ? 'Share can hide unknown composite storage through Settings'
            : 'Share can keep recognized debugger storage visible',
        (tester) async {
      final commands = <Map<String, dynamic>>[];
      await mount(tester, {
        'devices': [
          {
            ...device,
            'composite_msc': true,
            'advanced_msc': advanced,
            'squelch': !advanced,
          }
        ]
      }, action: commands.add);
      await tester.tap(find.text('USB'));
      await tester.pumpAndSettle();
      if (advanced) {
        expect(find.byType(Checkbox), findsNothing);
        await tester.tap(find.text('Settings'));
        await tester.pumpAndSettle();
      }
      expect(tester.widget<Checkbox>(find.byType(Checkbox)).value, !advanced);
      await tester.tap(find.byType(Checkbox));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Share'));
      await tester.pumpAndSettle();
      expect(commands.single['op'], 'share');
      expect(commands.single['squelch'], advanced);
    });
  }

  testWidgets('incoming Allow devices require no Attach action',
      (tester) async {
    final commands = <Map<String, dynamic>>[];
    final offer = {...device, 'local': false, 'state': 'offered'};
    await mount(
        tester,
        {
          'devices': [offer],
        },
        action: commands.add);
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(find.text('Attach'), findsNothing);
    expect(find.text('Decline'), findsNothing);
    expect(find.text('Waiting'), findsOneWidget);
    offer['state'] = 'active';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('Connected'), findsOneWidget);
    expect(commands, isEmpty);
  });

  testWidgets(
      'warnings require confirmation and protected devices cannot share',
      (tester) async {
    final status = <String, dynamic>{
      'error': '',
      'devices': [
        {...device, 'warnings': 7},
        {...device, 'id': 2, 'blocked': 'Protected input'},
        {...device, 'id': 3, 'blocked': 'Blocked'},
      ],
    };
    final commands = <Map<String, dynamic>>[];
    await mount(tester, status, action: commands.add);
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(find.text('Local Computer → alice'), findsWidgets);
    expect(find.textContaining('1-2.3'), findsWidgets);
    expect(find.text('Protected input'), findsOneWidget);
    expect(find.text('Blocked'), findsOneWidget);
    expect(find.text('Share'), findsOneWidget);
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    final warning = find.byType(AlertDialog);
    expect(warning, findsOneWidget);
    for (final text in ['file system', 'Bluetooth', 'stutter']) {
      expect(find.descendant(of: warning, matching: find.textContaining(text)),
          findsOneWidget);
    }
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(commands, isEmpty);
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    await tester
        .tap(find.descendant(of: warning, matching: find.text('Share')));
    await tester.pumpAndSettle();
    expect(commands.single, {
      'op': 'share',
      'session': 'login-1',
      'id': device['id'],
      'generation': 3,
      'warnings': 7,
      'confirmed': true,
    });
  });

  testWidgets(
      'a warning from a previous login cannot approve a reused device ID',
      (tester) async {
    final commands = <Map<String, dynamic>>[];
    final status = <String, dynamic>{
      'devices': [
        {...device, 'local': false, 'state': 'offered', 'warnings': 1},
      ],
    };
    await mount(tester, status, action: commands.add);
    await tester.tap(find.text('Offer'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Attach'));
    await tester.pumpAndSettle();
    status['session'] = 'login-2';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    await tester.tap(find.descendant(
        of: find.byType(AlertDialog), matching: find.text('Attach')));
    await tester.pumpAndSettle();
    expect(commands, isEmpty);
    await tester.tap(find.text('Decline'));
    await tester.pumpAndSettle();
    expect(commands.single, {
      'op': 'reject',
      'session': 'login-2',
      'id': device['id'],
      'generation': 3,
    });
  });

  testWidgets('USB failures and session loss do not show a connection',
      (tester) async {
    final status = <String, dynamic>{
      'error': 'USB share declined',
      'devices': [device],
    };
    await mount(tester, status, action: (command) {
      expect(command['session'], 'login-1');
      status['error'] = command['op'] == 'list' ? '' : 'Device unavailable';
    });
    await tester.tap(find.text('USB'));
    await tester.pumpAndSettle();
    expect(find.text('USB share declined'), findsOneWidget);
    await tester.tap(find.byIcon(Icons.refresh));
    await tester.pumpAndSettle();
    expect(find.text('USB share declined'), findsNothing);
    await tester.tap(find.text('Share'));
    await tester.pumpAndSettle();
    expect(find.text('Device unavailable'), findsOneWidget);
    expect(find.text('Connected'), findsNothing);
    status['available'] = false;
    status['error'] = '';
    await tester.pump(const Duration(seconds: 1));
    await tester.pump();
    expect(find.text('Disconnected'), findsOneWidget);
    expect(find.text('Share'), findsNothing);
  });

  testWidgets('an incoming debugger offers a per-device storage choice',
      (tester) async {
    tester.view.physicalSize = const Size(300, 490);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    final commands = <Map<String, dynamic>>[];
    final offer = {
      ...device,
      'state': 'offered',
      'local': false,
      'composite_msc': true,
      'warnings': 4,
      'squelch': true,
    };
    await mount(tester, {
      'export': false,
      'import': true,
      'devices': [offer]
    }, action: (command) {
      commands.add(command);
      offer['state'] = 'active';
    });
    await tester.tap(find.text('Offer'));
    await tester.pumpAndSettle();
    expect(find.text('alice → Local Computer'), findsOneWidget);
    expect(find.text('Decline'), findsOneWidget);
    expect(tester.widget<Checkbox>(find.byType(Checkbox)).value, isTrue);
    await tester.tap(find.byType(Checkbox));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Attach'));
    await tester.pumpAndSettle();
    expect(commands, isEmpty);
    await tester.tap(find.descendant(
        of: find.byType(AlertDialog), matching: find.text('Attach')));
    await tester.pumpAndSettle();
    expect(commands.single, {
      'op': 'confirm',
      'session': 'login-1',
      'id': device['id'],
      'generation': 3,
      'warnings': 4,
      'confirmed': true,
      'squelch': false,
    });
    await tester.tap(find.text('Detach'));
    await tester.pumpAndSettle();
    expect(commands.last['op'], 'detach');
  });

  testWidgets('an unrecognized debugger can opt in under Settings',
      (tester) async {
    final commands = <Map<String, dynamic>>[];
    await mount(
        tester,
        {
          'devices': [
            {
              ...device,
              'state': 'offered',
              'local': false,
              'composite_msc': true,
              'warnings': 4,
              'advanced_msc': true,
              'squelch': false,
            }
          ]
        },
        action: commands.add);
    await tester.tap(find.text('Offer'));
    await tester.pumpAndSettle();
    expect(find.byType(Checkbox), findsNothing);
    await tester.tap(find.text('Settings'));
    await tester.pumpAndSettle();
    expect(tester.widget<Checkbox>(find.byType(Checkbox)).value, isFalse);
    await tester.tap(find.byType(Checkbox));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Attach'));
    await tester.pumpAndSettle();
    expect(commands, isEmpty);
    await tester.tap(find.descendant(
        of: find.byType(AlertDialog), matching: find.text('Attach')));
    await tester.pumpAndSettle();
    expect(commands.single['op'], 'confirm');
    expect(commands.single['squelch'], isTrue);
  });

  testWidgets('standalone storage offers have no debugger storage choice',
      (tester) async {
    await mount(tester, {
      'devices': [
        {...device, 'state': 'offered', 'local': false, 'warnings': 1}
      ]
    });
    await tester.tap(find.text('Offer'));
    await tester.pumpAndSettle();
    expect(
        find.text('High network latency can slow file transfers. '
            'Disconnecting during a write can corrupt the file system.'),
        findsOneWidget);
    expect(find.text('Settings'), findsNothing);
    expect(find.byType(Checkbox), findsNothing);
  });
}

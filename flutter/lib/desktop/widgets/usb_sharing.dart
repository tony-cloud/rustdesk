import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';

typedef _Status = Map<String, dynamic>;

class UsbSharingButton extends StatefulWidget {
  final Future<String> Function(String) request;
  final String Function(String) translate;
  final Widget Function(VoidCallback open, bool incoming) builder;
  final void Function(VoidCallback)? checkClick;

  const UsbSharingButton({
    super.key,
    required this.request,
    required this.translate,
    required this.builder,
    this.checkClick,
  });

  void _localClick(VoidCallback action) {
    final check = checkClick;
    if (check == null) {
      action();
    } else {
      check(action);
    }
  }

  Future<_Status> _send(_Status command) async {
    try {
      return jsonDecode(await request(jsonEncode(command))) as _Status;
    } catch (error) {
      debugPrint('USB request failed: ${error.runtimeType}');
      return {'available': false};
    }
  }

  @override
  State<UsbSharingButton> createState() => _UsbSharingButtonState();
}

class _UsbSharingButtonState extends State<UsbSharingButton> {
  Timer? _timer;
  bool _available = false;
  bool _incoming = false;
  bool _open = false;

  @override
  void initState() {
    super.initState();
    _poll();
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  Future<void> _poll() async {
    final status = await widget._send({'op': 'status'});
    if (!mounted || _open) return;
    final available = status['available'] == true || status['failed'] == true;
    final incoming = (status['devices'] as List? ?? [])
        .any((d) => d['state'] == 'offered' && d['warnings'] != 0);
    if (_available != available || _incoming != incoming) {
      setState(() {
        _available = available;
        _incoming = incoming;
      });
    }
    // The host's connection manager may open before the USB handshake.
    if (status['unsupported'] != true) {
      _timer = Timer(const Duration(seconds: 3), _poll);
    }
  }

  Future<void> _show() async {
    if (!mounted || _open || !_available) return;
    _open = true;
    _timer?.cancel();
    final button = widget;
    await showDialog<void>(
      context: context,
      barrierDismissible: false,
      builder: (_) => _UsbSharingDialog(button: button),
    );
    if (!mounted) return;
    _open = false;
    _poll();
  }

  @override
  Widget build(BuildContext context) => _available
      ? widget.builder(() => widget._localClick(_show), _incoming)
      : const SizedBox.shrink();
}

class _UsbSharingDialog extends StatefulWidget {
  final UsbSharingButton button;

  const _UsbSharingDialog({required this.button});

  @override
  State<_UsbSharingDialog> createState() => _UsbSharingDialogState();
}

class _UsbSharingDialogState extends State<_UsbSharingDialog> {
  Timer? _timer;
  _Status? _status;
  Future<_Status>? _pending;
  bool _starting = false;
  String _translate(String key) => widget.button.translate(key);

  @override
  void initState() {
    super.initState();
    _send({'op': 'list'});
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  Future<void> _send(_Status command) async {
    _timer?.cancel();
    final starting = command['op'] == 'share' || command['op'] == 'confirm';
    if (starting) {
      setState(() => _starting = true);
    }
    // A late status reply must not overwrite a newer action's result.
    final request = _pending = widget.button._send(command);
    final status = await request;
    if (!mounted || request != _pending) return;
    setState(() {
      _status = status;
      // Dispatch queues the command. The next poll sees its result.
      _starting = starting && status['error'] == '';
    });
    _timer = Timer(Duration(milliseconds: _starting ? 250 : 1000),
        () => _send({'op': 'status'}));
  }

  @override
  Widget build(BuildContext context) {
    final status = _status;
    final session = status?['session'] as String? ?? '';
    final available = status?['available'] == true && session.isNotEmpty;
    final receiveOnly =
        available && status?['export'] == false && status?['import'] == true;
    final devices = (status?['devices'] as List? ?? []).cast<_Status>();
    final error = status?['error'] as String? ?? '';
    return Dialog(
      insetPadding: const EdgeInsets.all(10),
      child: SizedBox(
        width: 460,
        height: 490,
        child: Column(children: [
          Row(children: [
            const SizedBox(width: 12),
            Expanded(
              child: Text(_translate('USB devices'),
                  style: Theme.of(context).textTheme.titleMedium),
            ),
            if (receiveOnly && error.isNotEmpty)
              TextButton(
                onPressed: _starting
                    ? null
                    : () => _send({'op': 'list', 'session': session}),
                child: Text(_translate('Clear')),
              ),
            if (!receiveOnly)
              IconButton(
                tooltip: _translate('Refresh'),
                icon: const Icon(Icons.refresh),
                onPressed: available && !_starting
                    ? () => _send({'op': 'list', 'session': session})
                    : null,
              ),
            IconButton(
              tooltip: _translate('Close'),
              icon: const Icon(Icons.close),
              onPressed: () => Navigator.of(context).pop(),
            ),
          ]),
          if (status == null)
            const LinearProgressIndicator()
          else if (!available) ...[
            Text(error.isEmpty ? _translate('Disconnected') : error),
            if (status['failed'] == true)
              Text(_translate(
                  'Reconnect the remote desktop to try USB sharing again.')),
          ] else
            Expanded(
              child: ListView(
                padding: const EdgeInsets.symmetric(horizontal: 12),
                children: [
                  if (error.isNotEmpty)
                    Text(error,
                        style: TextStyle(
                            color: Theme.of(context).colorScheme.error)),
                  if (status['export'] == true && status['import'] == false)
                    Text(_translate(
                        'This computer can share USB devices but cannot receive them.')),
                  if (devices.isEmpty)
                    Text(_translate(receiveOnly
                        ? 'To use a USB device here, share it from the other computer.'
                        : 'No USB devices available')),
                  for (final device in devices)
                    _UsbDevice(
                      key: ValueKey((
                        session,
                        device['local'],
                        device['id'],
                        device['generation']
                      )),
                      device: device,
                      peer: status['peer'] as String,
                      translate: _translate,
                      onAction: (command) => widget.button._localClick(() {
                        if (mounted &&
                            _status?['session'] == session &&
                            ModalRoute.of(context)?.isCurrent == true) {
                          _send({'session': session, ...command});
                        }
                      }),
                      starting: _starting,
                    ),
                ],
              ),
            ),
        ]),
      ),
    );
  }
}

class _UsbDevice extends StatefulWidget {
  final _Status device;
  final String peer;
  final String Function(String) translate;
  final void Function(_Status command) onAction;
  final bool starting;

  const _UsbDevice({
    super.key,
    required this.device,
    required this.peer,
    required this.translate,
    required this.onAction,
    required this.starting,
  });

  @override
  State<_UsbDevice> createState() => _UsbDeviceState();
}

class _UsbDeviceState extends State<_UsbDevice> {
  late bool _squelch = widget.device['squelch'] == true;

  String _hex(int id) => id.toRadixString(16).padLeft(4, '0');

  // USB strings and peer names must not reorder or add lines to a prompt.
  String _display(String text) => text.replaceAll(
      RegExp(r'[\x00-\x1f\x7f-\x9f\u2028-\u202e\u2066-\u2069]'), '');

  @override
  Widget build(BuildContext context) {
    final d = widget.device;
    final onAction = widget.onAction;
    final t = widget.translate;
    final local = d['local'] == true;
    final state = d['state'];
    final blocked = d['blocked'] as String? ?? '';
    final warnings = d['warnings'] as int;
    final computer = t('Local Computer');
    final peer = _display(widget.peer);
    final port = local ? "${t('Port')} ${_display(d['port'])}" : "#${d['id']}";
    final direction = local ? '$computer → $peer' : '$peer → $computer';
    final label = _display(d['label']);
    final identity = '${_hex(d['vid'])}:${_hex(d['pid'])}   $port';
    final composite = d['composite_msc'] == true &&
        (local
            ? state == 'local' && warnings == 0
            : state == 'offered' && warnings & 1 == 0);
    final notices = [
      if (warnings & 1 != 0)
        t('High network latency can slow file transfers. Disconnecting during a write can corrupt the file system.'),
      if (warnings & 2 != 0)
        t('Paired Bluetooth keyboards and mice will disconnect from the sharing computer.'),
      if (warnings & 4 != 0)
        t('Audio or video from this USB device may stutter or stop.'),
    ];

    Widget storageChoice() => CheckboxListTile(
          contentPadding: EdgeInsets.zero,
          title: Text(t('Hide the debugger storage volume')),
          value: _squelch,
          onChanged: (value) => setState(() => _squelch = value == true),
        );

    Widget action(String op, String title) {
      final starting = op == 'share' || op == 'confirm';
      final confirm = starting && warnings != 0;
      return TextButton(
        onPressed: starting && widget.starting
            ? null
            : () async {
                if (confirm) {
                  final accepted = await showDialog<bool>(
                    context: context,
                    builder: (context) => AlertDialog(
                      scrollable: true,
                      title: Text(t('Warning')),
                      content: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(label),
                          Text(identity, textDirection: TextDirection.ltr),
                          Text(direction, textDirection: TextDirection.ltr),
                          const SizedBox(height: 12),
                          for (final notice in notices) Text(notice),
                        ],
                      ),
                      actions: [
                        TextButton(
                          onPressed: () => Navigator.of(context).pop(false),
                          child: Text(t('Cancel')),
                        ),
                        TextButton(
                          onPressed: () => Navigator.of(context).pop(true),
                          child: Text(t(title)),
                        ),
                      ],
                    ),
                  );
                  if (accepted != true || !mounted) return;
                }
                onAction({
                  'op': op,
                  'id': d['id'],
                  'generation': d['generation'],
                  if (starting) 'warnings': warnings,
                  if (confirm) 'confirmed': true,
                  if (starting && composite) 'squelch': _squelch,
                });
              },
        child: Text(t(title)),
      );
    }

    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const Divider(),
        Text(label, style: Theme.of(context).textTheme.titleSmall),
        Text(identity, textDirection: TextDirection.ltr),
        Text(direction, textDirection: TextDirection.ltr),
        if (blocked.isNotEmpty)
          Text(blocked,
              style: TextStyle(color: Theme.of(context).colorScheme.error))
        else if (state == 'local' || (state == 'offered' && warnings != 0)) ...[
          for (final notice in notices) Text(notice),
          if (composite)
            if (d['advanced_msc'] == true)
              ExpansionTile(
                tilePadding: EdgeInsets.zero,
                title: Text(t('Settings')),
                children: [storageChoice()],
              )
            else
              storageChoice(),
          Wrap(children: [
            if (state == 'offered') action('reject', 'Decline'),
            if (warnings & ~7 == 0)
              if (state == 'local')
                action('share', 'Share')
              else
                action('confirm', 'Attach'),
          ]),
        ] else if (state == 'offered')
          Text(t('Waiting'))
        else if (state == 'pending' || state == 'active')
          Wrap(crossAxisAlignment: WrapCrossAlignment.center, children: [
            Text(t(state == 'active' ? 'Connected' : 'Waiting')),
            action('detach', state == 'active' ? 'Detach' : 'Cancel'),
          ]),
      ],
    );
  }
}

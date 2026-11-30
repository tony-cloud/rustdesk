const kHardwareKvmView = 'hardware-kvm-view';
const kHardwareKvmControl = 'hardware-kvm-control';

bool isHardwareKvmLoginMethod(String method) =>
    method == kHardwareKvmView || method == kHardwareKvmControl;

class HardwareKvmFrame {
  const HardwareKvmFrame(this.round, this.receipt, this.texture);

  final int? round;
  final int receipt;
  final bool texture;
}

class HardwareKvmStatus {
  const HardwareKvmStatus(this.target, this.capture, this.input);

  final String target;
  final int capture;
  final int input;

  bool get captureLive => capture == 2 || capture == 3;
  bool get controlling => captureLive && input == 2;

  static HardwareKvmStatus? fromEvent(Map<String, dynamic> event) {
    if (event['version'] != '1' || event['target'] is! String) return null;
    final capture = int.tryParse(event['capture']?.toString() ?? '');
    final input = int.tryParse(event['input']?.toString() ?? '');
    if (capture == null || input == null) return null;
    return HardwareKvmStatus(event['target'], capture, input);
  }

  String get captureLabel => switch (capture) {
    2 => 'Video stream active (HDMI signal unknown)',
    3 => 'HDMI signal locked',
    4 => 'Capture unavailable',
    5 => 'HDMI signal lost',
    _ => 'Waiting for capture',
  };

  String get inputLabel => switch (input) {
    1 => 'Waiting for input',
    2 => 'Input active',
    3 => 'Input is busy',
    4 => 'Input denied',
    5 => 'Input unavailable',
    6 => 'Target USB is not enumerated',
    7 => 'Input release unconfirmed',
    _ => 'View only',
  };
}

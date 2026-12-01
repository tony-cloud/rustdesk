import 'dart:async';
import 'dart:convert';
import 'dart:js' as js;

export 'bridge.dart' show webDownloadSingleFile, webRetireStreamingDownload;

Future<void> webselectFiles({required String sessionId, required bool is_folder}) async {
  return Future.sync(() => js.context.callMethod(
      'setByName', ['select_files', is_folder, null, sessionId]));
}

Future<void> webSendLocalFiles(
    {required String sessionId,
    required int handleIndex,
    required int actId,
    required String path,
    required String to,
    required int fileNum,
    required bool includeHidden,
    required bool isRemote}) {
  return Future(() => js.context.callMethod('setByName', [
        'send_local_files',
        jsonEncode({
          'id': actId,
          'handle_index': handleIndex,
          'path': path,
          'to': to,
          'file_num': fileNum,
          'include_hidden': includeHidden,
          'is_remote': isRemote,
        }),
        null,
        sessionId,
      ]));
}

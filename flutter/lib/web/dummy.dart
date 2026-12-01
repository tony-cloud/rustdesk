Future<void> webselectFiles({required String sessionId, required bool is_folder}) async {
  throw UnimplementedError("webselectFiles");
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
  throw UnimplementedError("webSendLocalFiles");
}

Future<void> loadLocalTerminalFontIfNeeded() async {}

bool? webDownloadSingleFile({
  required String sessionId,
  required int actId,
  required String path,
  required String name,
  required int listedSize,
  required bool includeHidden,
}) =>
    null;

void webRetireStreamingDownload(String? sessionId) {}

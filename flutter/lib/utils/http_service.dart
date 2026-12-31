import 'dart:async';
import 'dart:convert';
import 'package:flutter/foundation.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:http/http.dart' as http;
import 'package:uuid/uuid.dart';
import '../models/platform_model.dart';
import 'package:flutter_hbb/common.dart';
export 'package:http/http.dart' show Response;

enum HttpMethod { get, post, put, delete }

class HttpDispatchCancelled implements Exception {
  const HttpDispatchCancelled();
}

final _webAccountRevisionKey = Object();

String? captureWebAccountRevision() =>
    isWeb || kIsWeb ? bind.mainGetCommonSync(key: 'web-account-revision') : null;

String? webAccountOperationRevision() =>
    Zone.current[_webAccountRevisionKey] as String?;

bool isCurrentWebAccount([String? expectedRevision]) {
  final revision = expectedRevision ?? webAccountOperationRevision();
  return revision == null || revision == captureWebAccountRevision();
}

Future<T> runWebAccountOperation<T>(Future<T> Function() action) {
  if ((!isWeb && !kIsWeb) || webAccountOperationRevision() != null) {
    return action();
  }
  return runZoned(action, zoneValues: {
    _webAccountRevisionKey: captureWebAccountRevision(),
  });
}

class HttpService {
  Future<http.Response> getBoundAuditGuid(Uri url, String token) async {
    // Rust strips this per-request key before sending the authenticated GET.
    final key = url.replace(fragment: 'bound-audit-${const Uuid().v4()}');
    await bind.mainHttpRequest(
        url: key.toString(),
        method: 'get',
        header: jsonEncode({'Authorization': 'Bearer $token'}));
    return _parseHttpResponse(await _pollForResponse(key.toString()),
        sensitive: true);
  }

  Future<http.Response> sendRequest(
    Uri url,
    HttpMethod method, {
    Map<String, String>? headers,
    dynamic body,
    bool accountLogin = false,
    String? accountRevision,
    String? Function()? buildBodyBeforeDispatch,
  }) async {
    headers ??= {'Content-Type': 'application/json'};

    dynamic requestBody() => buildBodyBeforeDispatch == null
        ? body
        : buildBodyBeforeDispatch() ?? (throw const HttpDispatchCancelled());

    if ((isWeb || kIsWeb) &&
        (accountLogin ||
            headers.keys.any((key) => key.toLowerCase() == 'authorization'))) {
      final purpose = accountLogin ? 'login' : 'account';
      final revision = accountRevision ??
          webAccountOperationRevision() ??
          captureWebAccountRevision();
      final requestId = '$purpose:$revision:${const Uuid().v4()}';
      await bind.mainHttpRequest(
          url: url.toString(),
          method: method.name,
          body: requestBody(),
          header: jsonEncode(headers),
          hint: requestId);
      final result =
          await bind.mainGetHttpStatus(url: url.toString(), hint: requestId);
      if (result == null) {
        throw StateError('The API request failed');
      }
      return _parseHttpResponse(result);
    }

    // Rust verifies the saved account and forbids redirects for this request.
    final connectionGeo = method == HttpMethod.post &&
        url.path.endsWith('/api/ip-geo/connection');
    var useFlutterHttp = (isWeb || kIsWeb);
    if (!useFlutterHttp && !connectionGeo) {
      final enableFlutterHttpOnRust =
          mainGetLocalBoolOptionSync(kOptionEnableFlutterHttpOnRust);
      // Use flutter http if:
      // Not `enableFlutterHttpOnRust` and no proxy is set
      useFlutterHttp =
          !(enableFlutterHttpOnRust || await bind.mainGetProxyStatus());
    }

    if (useFlutterHttp) {
      return await _pollFlutterHttp(url, method,
          headers: headers, body: requestBody());
    }

    String headersJson = jsonEncode(headers);
    String methodName = method.toString().split('.').last;
    await bind.mainHttpRequest(
        url: url.toString(),
        method: methodName.toLowerCase(),
        body: requestBody(),
        header: headersJson);

    var resJson = await _pollForResponse(url.toString());
    return _parseHttpResponse(resJson, sensitive: connectionGeo);
  }

  // Bounds only the pure-Dart branch below, which the OS would otherwise
  // let hang forever (e.g. a black-holed TLS handshake), see #15700.
  // The Rust branch has its own 12s-per-attempt timeouts and must be
  // awaited to completion: a Dart-side timeout there would race the
  // URL-keyed ASYNC_HTTP_STATUS entry of the abandoned request.
  static const _requestTimeout = Duration(seconds: 30);

  Future<http.Response> _pollFlutterHttp(
    Uri url,
    HttpMethod method, {
    Map<String, String>? headers,
    dynamic body,
  }) async {
    final client = http.Client();
    try {
      var response = http.Response('', 400);

      switch (method) {
        case HttpMethod.get:
          response =
              await client.get(url, headers: headers).timeout(_requestTimeout);
          break;
        case HttpMethod.post:
          response = await client
              .post(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        case HttpMethod.put:
          response = await client
              .put(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        case HttpMethod.delete:
          response = await client
              .delete(url, headers: headers, body: body)
              .timeout(_requestTimeout);
          break;
        default:
          throw Exception('Unsupported HTTP method');
      }

      return response;
    } finally {
      client.close();
    }
  }

  Future<String> _pollForResponse(String url) async {
    String? responseJson = " ";
    while (responseJson == " ") {
      responseJson = await bind.mainGetHttpStatus(url: url);
      if (responseJson == null) {
        throw Exception('The HTTP request failed');
      }
      if (responseJson == " ") {
        await Future.delayed(const Duration(milliseconds: 100));
      }
    }
    return responseJson!;
  }

  http.Response _parseHttpResponse(String responseJson,
      {bool sensitive = false}) {
    try {
      var parsedJson = jsonDecode(responseJson);
      String body = parsedJson['body'];
      Map<String, String> headers = {};
      for (var key in parsedJson['headers'].keys) {
        headers[key] = parsedJson['headers'][key];
      }
      int statusCode = parsedJson['status_code'];
      return http.Response(body, statusCode, headers: headers);
    } catch (e) {
      if (sensitive || isWeb || kIsWeb) {
        throw const FormatException('The account server returned an invalid response');
      }
      print('Failed to parse response\n$responseJson\nError:\n$e');
      throw Exception('Failed to parse response.\n$responseJson');
    }
  }
}

Future<http.Response> get(Uri url, {Map<String, String>? headers}) async {
  return await HttpService().sendRequest(url, HttpMethod.get, headers: headers);
}

Future<http.Response> post(Uri url,
    {Map<String, String>? headers,
    Object? body,
    Encoding? encoding,
    bool accountLogin = false,
    String? accountRevision,
    String? Function()? buildBodyBeforeDispatch}) async {
  return await HttpService().sendRequest(url, HttpMethod.post,
      body: body, headers: headers, accountLogin: accountLogin,
      accountRevision: accountRevision,
      buildBodyBeforeDispatch: buildBodyBeforeDispatch);
}

Future<http.Response> put(Uri url,
    {Map<String, String>? headers,
    Object? body,
    Encoding? encoding,
    String? Function()? buildBodyBeforeDispatch}) async {
  return await HttpService().sendRequest(url, HttpMethod.put,
      body: body, headers: headers,
      buildBodyBeforeDispatch: buildBodyBeforeDispatch);
}

Future<http.Response> delete(Uri url,
    {Map<String, String>? headers, Object? body, Encoding? encoding}) async {
  return await HttpService()
      .sendRequest(url, HttpMethod.delete, body: body, headers: headers);
}

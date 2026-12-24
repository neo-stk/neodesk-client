// What a failed pull of the Devices tab means for the account, and what the
// tab says about it (L500, L507).

import 'package:flutter_hbb/common/widgets/nd/nd_window.dart' show tr;

/// The server refused a sealed request (its replay check). That says
/// nothing about the account token.
const kSecureEnvelopeRejected = 'secure_envelope_rejected';

/// No NeoDesk service took the window's call to seal it
/// (src/hbbs_http/sealed_calls.rs).
const kServiceUnavailable = 'neodesk_service_unavailable';

/// The server's key can't be verified, so no request goes to it
/// (src/hbbs_http/sealed_calls.rs).
const kKeyRefused = 'neodesk_key_refused';

/// The server, or something in front of it, takes no more requests just now.
const kServerBusy = 'neodesk_server_busy';

/// The error of an answer with [statusCode], null when it is up to the body.
/// A 429 comes with many texts, or with none from a proxy.
String? groupPullStatusError(int statusCode) =>
    statusCode == 429 ? kServerBusy : null;

/// Whether an answer with [statusCode] and the error [error] means the
/// account token is no longer valid, so the person is signed out. A refused
/// envelope keeps a fresh sign-in.
bool groupPullSignsOut(int statusCode, String error) =>
    statusCode == 401 && error != kSecureEnvelopeRejected;

/// The Devices tab's sentence for the error [error] of a pull, null for an
/// error the tab shows as it is.
String? groupPullErrorText(String error) {
  switch (error) {
    case kServiceUnavailable:
      return tr('nd-devices-no-service');
    case kSecureEnvelopeRejected:
      return tr('nd-devices-envelope-rejected');
    case kKeyRefused:
      return tr('nd-devices-key-refused');
    case kServerBusy:
      return tr('nd-devices-server-busy');
  }
  return null;
}

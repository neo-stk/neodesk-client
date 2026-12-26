// The API server an account signed in on. Its token belongs to that server
// only: when the computer joins another server (an invite, a pairing code,
// the installer, the command line), the app signs out at the old server
// instead of sending the old token to the new one.

/// The local option with the API server of the signed-in account.
const kAccountApiServerOption = 'neodesk-account-api-server';

String _normal(String api) => api.trim().replaceAll(RegExp(r'/+$'), '');

/// What [AccountServerGuard.check] does.
enum AccountServerStep {
  /// No account signed in, or it belongs to this server.
  keep,

  /// An account from before this check existed: it is taken to belong to
  /// the server of now, which is remembered.
  remember,

  /// The account belongs to another server: sign out there.
  signOut,
}

/// The step for an account with [token], signed in on [remembered], while
/// the computer uses the API server [current].
AccountServerStep accountServerStep(
    {required String token,
    required String remembered,
    required String current}) {
  if (token.isEmpty) return AccountServerStep.keep;
  if (_normal(remembered).isEmpty) return AccountServerStep.remember;
  return _normal(remembered) == _normal(current)
      ? AccountServerStep.keep
      : AccountServerStep.signOut;
}

/// Keeps the account to the server it signed in on. The reads and writes
/// are passed in, so the rule runs without the client core.
class AccountServerGuard {
  AccountServerGuard({
    required this.token,
    required this.readOption,
    required this.writeOption,
    required this.apiServer,
    required this.signOut,
  });

  final String Function() token;
  final String Function(String key) readOption;
  final Future<void> Function(String key, String value) writeOption;
  final Future<String> Function() apiServer;

  /// Signs out at the API server given: tells it, then forgets the account.
  final Future<void> Function(String apiServer) signOut;

  Future<bool>? _running;

  /// Remembers the server of now for the account that just signed in.
  Future<void> remember() async =>
      writeOption(kAccountApiServerOption, _normal(await apiServer()));

  /// Signs out when the account belongs to another server than the one the
  /// computer uses now. True when it signed out. A caller during another
  /// check waits for that one: signed out there is signed out here, unless
  /// somebody signed in since, and after a keep it looks itself, as the
  /// server may have changed.
  Future<bool> check() async {
    for (var other = _running; other != null; other = _running) {
      if (await other && token().isEmpty) return true;
    }
    final check = _check();
    _running = check;
    try {
      return await check;
    } finally {
      _running = null;
    }
  }

  Future<bool> _check() async {
    final remembered = readOption(kAccountApiServerOption);
    final current = await apiServer();
    switch (accountServerStep(
        token: token(), remembered: remembered, current: current)) {
      case AccountServerStep.keep:
        return false;
      case AccountServerStep.remember:
        await writeOption(kAccountApiServerOption, _normal(current));
        return false;
      case AccountServerStep.signOut:
        await signOut(_normal(remembered));
        // Somebody may have signed in at the new server meanwhile
        if (token().isEmpty) await writeOption(kAccountApiServerOption, '');
        return true;
    }
  }
}

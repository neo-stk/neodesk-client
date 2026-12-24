/// Which cursor shapes of a session are kept.
///
/// A device names each shape once and afterwards sends only its id, and some
/// programs make new shapes all the time (animated cursors do it for every
/// frame). So the ones used least recently go when all of them together take
/// more than [maxBytes].
class CursorStore {
  static const maxBytes = 64 * 1024 * 1024;

  CursorStore({this.limit = maxBytes});

  final int limit;
  // The one used last is at the end
  final _sizes = <String, int>{};
  int _total = 0;

  /// Notes that the shape [id] was used.
  void use(String id) {
    final size = _sizes.remove(id);
    if (size != null) _sizes[id] = size;
  }

  /// Adds the shape [id] of [bytes] and returns the ids that have to go.
  /// [shown], the one on the screen, stays.
  List<String> add(String id, int bytes, {required String shown}) {
    _total += bytes - (_sizes.remove(id) ?? 0);
    _sizes[id] = bytes;
    final gone = <String>[];
    for (final old in _sizes.keys.toList()) {
      if (_total <= limit) break;
      if (old == id || old == shown) continue;
      _total -= _sizes.remove(old)!;
      gone.add(old);
    }
    return gone;
  }

  void clear() {
    _sizes.clear();
    _total = 0;
  }
}

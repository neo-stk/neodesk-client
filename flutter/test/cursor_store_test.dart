import 'package:flutter_hbb/models/cursor_store.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('the shapes used least recently go first, the shown one stays', () {
    final store = CursorStore(limit: 30);
    expect(store.add('a', 10, shown: 'a'), isEmpty);
    expect(store.add('b', 10, shown: 'a'), isEmpty);
    expect(store.add('c', 10, shown: 'a'), isEmpty);
    store.use('b');
    expect(store.add('d', 10, shown: 'a'), ['c']);
    expect(store.add('e', 20, shown: 'a'), ['b', 'd']);
  });

  test('a shape sent again counts once', () {
    final store = CursorStore(limit: 30);
    for (var i = 0; i < 10; i++) {
      expect(store.add('a', 10, shown: ''), isEmpty);
    }
    expect(store.add('b', 20, shown: ''), isEmpty);
    expect(store.add('c', 1, shown: ''), ['a']);
  });
}

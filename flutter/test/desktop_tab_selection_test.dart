import 'package:flutter/widgets.dart';
import 'package:flutter_hbb/desktop/widgets/tabbar_widget.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('closing a tab on either side keeps the same computer active', () {
    final state = DesktopTabState();
    for (final name in ['A', 'B', 'C', 'D']) {
      state.tabs.add(TabInfo(key: name, label: name, page: const SizedBox()));
    }
    state.selected = 1;
    state.removeAt(2);
    expect(state.selectedTabInfo.key, 'B');
    state.removeAt(2);
    expect(state.selectedTabInfo.key, 'B');
    state.removeAt(0);
    expect(state.selectedTabInfo.key, 'B');
  });

  test('closing the active tab selects a neighbour when one remains', () {
    final state = DesktopTabState();
    for (final name in ['A', 'B', 'C']) {
      state.tabs.add(TabInfo(key: name, label: name, page: const SizedBox()));
    }
    state.selected = 1;
    state.removeAt(1);
    expect(state.selectedTabInfo.key, 'C');
    state.removeAt(1);
    expect(state.selectedTabInfo.key, 'A');
    state.removeAt(0);
    expect(state.selected, 0);
  });
}

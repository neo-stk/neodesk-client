// neodesk-client: during a remote session the chat panel is an overlay entry
// in the remote page's overlay host, and the session toolbar is lifted into
// that same host's upper layer. The chat must insert itself below the toolbar
// so the toolbar and any menu it has open (e.g. the display menu) stay above
// the chat instead of being covered by it.

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart' show SessionID, translateForTest;
import 'package:flutter_hbb/common/widgets/overlay.dart';
import 'package:flutter_hbb/models/chat_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Session extends Fake implements FFI {
  @override
  final SessionID sessionId = const Uuid().v4obj();
}

// Kept here: the model only has a weak reference to it.
final _session = _Session();

void main() {
  // The toolbar and the chat both fill the host so a tap in the middle lands
  // on whichever paints on top; the counters say which one that was.
  Future<({int toolbar, int chat})> taps(
    WidgetTester tester, {
    required bool liftToolbar,
  }) async {
    translateForTest = (text) => text;
    addTearDown(() => translateForTest = null);

    var toolbarTaps = 0;
    var chatTaps = 0;
    final state = BlockableOverlayState();
    state.onMiddleBlockedClick = () => state.setMiddleBlocked(false);
    final toolbar = OverlayEntry(
      builder: (_) => GestureDetector(
        behavior: HitTestBehavior.opaque,
        onTap: () => toolbarTaps++,
        child: const SizedBox.expand(),
      ),
    );
    addTearDown(toolbar.remove);
    if (liftToolbar) state.toolbarOverlayEntry = toolbar;

    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: BlockableOverlay(
          state: state,
          underlying: const SizedBox.expand(),
          upperLayer: [toolbar],
        ),
      ),
    ));
    await tester.pumpAndSettle();

    final model = ChatModel(WeakReference(_session));
    addTearDown(model.dispose);
    model.setOverlayState(state);
    final chat = OverlayEntry(
      builder: (_) => GestureDetector(
        behavior: HitTestBehavior.opaque,
        onTap: () => chatTaps++,
        child: const SizedBox.expand(),
      ),
    );
    addTearDown(chat.remove);
    model.insertChatOverlayEntry(state.state!, chat);
    await tester.pump();

    await tester.tapAt(tester.getCenter(find.byType(Scaffold)));
    await tester.pump();
    return (toolbar: toolbarTaps, chat: chatTaps);
  }

  testWidgets('an open toolbar menu stays above the chat window', (tester) async {
    final t = await taps(tester, liftToolbar: true);
    expect(t.toolbar, 1, reason: 'the toolbar (and its menus) is on top');
    expect(t.chat, 0, reason: 'the chat no longer covers the toolbar');
  });

  testWidgets('without the toolbar lifted, the chat is on top as before',
      (tester) async {
    final t = await taps(tester, liftToolbar: false);
    expect(t.chat, 1);
    expect(t.toolbar, 0);
  });
}

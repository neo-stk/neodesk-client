// neodesk-client: during a remote session the chat panel is an overlay entry
// kept in the remote page's overlay host. A reconnect rebuilds that host, so
// the open panel is thrown away with it. The model must not keep reading
// "open" afterwards, or the first click on Chat only toggles it back to
// "closed" and the panel needs a second click.

import 'package:dash_chat_2/dash_chat_2.dart';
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

/// Stands in for the real chat window so the test drives the open/close
/// bookkeeping without rendering the whole panel or the global FFI. The
/// reconnect reset under test lives in the inherited [setOverlayState]; here
/// only the actual overlay insert and removal are replaced, and [toggle]
/// mirrors the desktop branch of the real toggleChatOverlay (which also asks
/// the global FFI for the soft keyboard, a no-op on desktop).
class _TestChatModel extends ChatModel {
  _TestChatModel(WeakReference<FFI> parent) : super(parent);

  @override
  showChatWindowOverlay({Offset? chatInitPos}) {
    if (chatWindowOverlayEntry != null) return;
    chatWindowOverlayEntry = OverlayEntry(builder: (_) => const SizedBox());
  }

  @override
  hideChatWindowOverlay() {
    chatWindowOverlayEntry = null;
  }

  void toggle() {
    if (chatWindowOverlayEntry == null) {
      showChatWindowOverlay();
    } else {
      hideChatWindowOverlay();
    }
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test(
      'the chat panel opens on the first click after a reconnect, keeping its '
      'messages and draft', () {
    translateForTest = (text) => text;
    addTearDown(() => translateForTest = null);

    final model = _TestChatModel(WeakReference(_session));
    addTearDown(model.dispose);

    model.setOverlayState(BlockableOverlayState());

    // Open the chat over the session, with a message and an unsent draft.
    final key = MessageKey('peer', ChatModel.clientModeID);
    model.insertMessage(
        key,
        ChatMessage(
            user: ChatUser(id: 'peer', firstName: 'Alex'),
            text: 'can you see my screen?',
            createdAt: DateTime(2026, 12, 31)));
    model.textController.text = 'yes, one moment';
    model.toggle();
    final openEntry = model.chatWindowOverlayEntry;
    expect(openEntry, isNotNull, reason: 'the panel is open');

    // A reconnect rebuilds the remote page's overlay host.
    model.setOverlayState(BlockableOverlayState());

    // The first click on the Chat button must bring the panel back.
    model.toggle();
    expect(model.chatWindowOverlayEntry, isNotNull,
        reason: 'the first click after a reconnect reopens the panel');
    expect(model.chatWindowOverlayEntry, isNot(same(openEntry)),
        reason: 'a fresh entry in the new overlay host, not the stale one');

    // The conversation and the unsent draft are still there.
    expect(model.messages[key]!.chatMessages.single.text,
        'can you see my screen?');
    expect(model.textController.text, 'yes, one moment');
  });
}

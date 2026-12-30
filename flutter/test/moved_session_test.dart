import 'package:dash_chat_2/dash_chat_2.dart';
import 'package:flutter_hbb/common.dart' show SessionID, translateForTest;
import 'package:flutter_hbb/models/chat_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _Session extends Fake implements FFI {
  @override
  final SessionID sessionId = const Uuid().v4obj();
}

final _session = _Session();

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('a moved chat keeps authors, times, order and the unsent draft', () {
    translateForTest = (text) => text;
    addTearDown(() => translateForTest = null);
    final source = ChatModel(WeakReference(_session));
    final dest = ChatModel(WeakReference(_session));
    addTearDown(source.dispose);
    addTearDown(dest.dispose);
    expect(source.chatForMove('peer'), isNull);

    final key = MessageKey('peer', ChatModel.clientModeID);
    final when = DateTime(2026, 8, 24);
    source.insertMessage(
        key,
        ChatMessage(
            user: ChatUser(id: 'peer', firstName: 'Alex'),
            text: 'hello',
            createdAt: when));
    source.insertMessage(
        key, ChatMessage(user: source.me, text: 'hi', createdAt: when));
    source.textController.text = 'still typing';
    final cache = CachedPeerData();
    final moved = CachedPeerData.fromString(
        cache.encode(movedChat: source.chatForMove('peer')))!;
    dest.restoreMovedChat('peer', moved.movedChat!);

    final messages = dest.messages[dest.currentKey]!.chatMessages;
    expect(messages.map((m) => m.text), ['hi', 'hello']);
    expect(messages.first.user, same(dest.me));
    expect(messages.last.user.firstName, 'Alex');
    expect(dest.currentUser?.firstName, 'Alex');
    expect(messages.last.createdAt, when);
    expect(dest.textController.text, 'still typing');
    expect(CachedPeerData.fromString(cache.toString())!.movedChat, isNull);
  });
}

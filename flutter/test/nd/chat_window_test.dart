// The chat window and the Home entry (the console's chat PROTOCOL.md,
// section 9): what the person sees, the keyboard, the screen reader labels,
// German, and the client's small windows.

import 'dart:async';
import 'dart:convert';
import 'dart:math';


import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_hbb/common/nd_format.dart';
import 'package:flutter_hbb/common/widgets/nd/nd.dart'
    show NdIcons, NdMenuItem, ndTextDirection;
import 'package:flutter_hbb/desktop/pages/nd_chat_page.dart';
import 'package:flutter_hbb/models/nd_chat_model.dart';
import 'package:flutter_test/flutter_test.dart';

import 'chat_fakes.dart';
import 'harness.dart';

class Actions {
  final picked = <List<NdChatLocalFile>>[];
  final saved = <String>[];
  final opened = <Uri>[];
  final helperAsked = <String>[];
  Uint8List? helperBytes;

  /// Holds the helper's picture until it is completed.
  Completer<void>? helperHold;
  Completer<Uint8List?>? pictureHold;
  final picturesAsked = <String>[];
  Uint8List? pictureBytes;
  String? saveTo = '/home/me/Downloads/report.pdf';

  NdChatPageActions get it => NdChatPageActions(
        pickFiles: () async => picked.isEmpty ? [] : picked.removeAt(0),
        saveFile: (f) async {
          saved.add(f.id);
          return saveTo;
        },
        picture: (f) async {
          picturesAsked.add(f.name);
          if (pictureHold != null) return pictureHold!.future;
          return pictureBytes;
        },
        openLink: opened.add,
        helperPicture: (version) async {
          helperAsked.add(version);
          await helperHold?.future;
          return helperBytes;
        },
      );
}

class Chat {
  Chat() {
    model = NdChatModel(
        connect: server.connect,
        files: files,
        random: Random(1),
        now: () => t0.add(const Duration(minutes: 5)));
    model.start();
  }

  final server = Server();
  final files = FakeFiles();
  late final NdChatModel model;
  final actions = Actions();
  final focused = ValueNotifier(true);
  var closed = 0;

  void serve(Map<String, dynamic> f) => server.last.serve(f);

  void open({List<Map<String, dynamic>> messages = const [], List<Map<String, dynamic>> reads = const [], Object? helper}) {
    serve(welcome());
    serve({
      'type': 'history',
      'conversation_id': device,
      'before': '0',
      'more': false,
      'messages': messages,
      'reads': reads,
    });
    serve({'type': 'helper', 'name': helper, 'state': 'open'});
  }

  Widget page() => NdChatPage(
        model: model,
        actions: actions.it,
        onClose: () => closed++,
        windowFocused: focused,
      );
}

/// Pumps the chat page, runs [body] and takes everything down again so no
/// timer of the model outlives the test.
Future<void> withChat(WidgetTester tester, Future<void> Function(Chat chat) body,
    {Size size = const Size(520, 640),
    String lang = 'en',
    Brightness brightness = Brightness.light,
    void Function(Chat chat)? before}) async {
  final chat = Chat();
  before?.call(chat);
  await pumpScreen(tester, chat.page(), size: size, lang: lang, brightness: brightness);
  await tester.pump();
  await body(chat);
  await tester.pumpWidget(const SizedBox());
  chat.model.dispose();
  await tester.pump(const Duration(seconds: 5));
}

Map<String, dynamic> file(String name, int size, {bool picture = false}) => {
      'id': (name.hashCode.toRadixString(16) * 8).substring(0, 32).padRight(32, '0'),
      'name': name,
      'type': picture ? 'image/png' : 'application/pdf',
      'size_bytes': size,
      if (picture) 'width': 800,
      if (picture) 'height': 600,
      'url': '/api/chat/files/x',
    };

Future<void> enter(WidgetTester tester, String text) async {
  await tester.enterText(find.byType(TextField), text);
  await tester.pump();
}

Future<void> key(WidgetTester tester, LogicalKeyboardKey k, {bool shift = false}) async {
  if (shift) await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
  await tester.sendKeyEvent(k);
  if (shift) await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
  await tester.pump();
}

/// The chat window's size in the screenshots.
const chatShotSize = Size(472, 600);

/// Fills [chat] with a conversation about a printer, with a picture, a
/// file, a reply, a reaction and Anna typing.
Future<void> showConversation(WidgetTester tester, Chat chat) async {
  chat.open(helper: 'Anna Weber', messages: [
    msg(1, from: me, text: 'Hello, my printer stopped working this morning. It blinks orange.'),
    msg(2, text: 'Hi, I am looking at it now. Can you send a screenshot of the error?'),
    {...msg(3, from: me, text: ''), 'attachments': [file('error.png', 48213, picture: true)]},
    {
      ...msg(4, text: 'Thanks. E-42 is the paper sensor, I will restart the spooler. Steps: https://help.example.com/e42'),
      'reply_to': {'id': '3', 'from_name': 'reception-01', 'preview': '', 'deleted': false},
      'reactions': {'👍': [me]},
    },
    {...msg(5, text: 'The driver, in case you need it again:'), 'attachments': [file('printer-driver.zip', 3355443)]},
    msg(6, from: me, text: 'Works again, thank you!'),
  ], reads: [readOf(anna, 6)]);
  chat.serve({'type': 'typing', 'conversation_id': device, 'from': anna});
  await tester.pump();
  await tester.pump();
}

void main() {
  testWidgets('says who helps, or that nobody took it yet, or that it was closed', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(helper: null);
      await tester.pump();
      expect(find.text('Waiting for someone'), findsOneWidget);
      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open'});
      await tester.pump();
      expect(find.text('Anna Weber is helping you'), findsOneWidget);
      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'closed'});
      await tester.pump();
      expect(find.text('This conversation was closed. Write to open it again.'), findsOneWidget);
    });
  });

  testWidgets("shows the helper's picture beside who helps, or their initials", (tester) async {
    await withChat(tester, (chat) async {
      chat.actions.helperBytes = base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC');
      chat.open(helper: null);
      await tester.pump();
      expect(find.byKey(const ValueKey('nd-chat-helper-avatar')), findsNothing);

      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open'});
      await tester.pump();
      final avatar = find.byKey(const ValueKey('nd-chat-helper-avatar'));
      expect(avatar, findsOneWidget);
      expect(find.descendant(of: avatar, matching: find.text('AW')), findsOneWidget);
      expect(chat.actions.helperAsked, isEmpty);

      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open', 'picture': 'v1'});
      await tester.pump();
      await tester.pump();
      expect(chat.actions.helperAsked, ['v1']);
      expect(find.descendant(of: avatar, matching: find.byKey(const ValueKey('nd-avatar-picture'))),
          findsOneWidget);

      // A new picture is fetched once; a closed conversation shows none
      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open', 'picture': 'v2'});
      await tester.pump();
      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open', 'picture': 'v2'});
      await tester.pump();
      expect(chat.actions.helperAsked, ['v1', 'v2']);
      chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'closed', 'picture': 'v2'});
      await tester.pump();
      expect(find.byKey(const ValueKey('nd-chat-helper-avatar')), findsNothing);
    });
  });

  testWidgets('shows the staff name on their messages, the day, edited, deleted and replies', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        msg(1, text: 'The printer blinks orange', from: me),
        msg(2, text: 'Hi, I am looking at it now.', editedAt: t0.millisecondsSinceEpoch),
        msg(3, deleted: true),
        {
          ...msg(4, text: 'Restart it please'),
          'reply_to': {'id': '1', 'from_name': 'reception-01', 'preview': 'The printer blinks orange', 'deleted': false},
        },
        {
          ...msg(5, text: 'And this?'),
          'reply_to': {'id': '3', 'from_name': 'Anna Weber', 'preview': '', 'deleted': true},
        },
      ]);
      await tester.pump();
      expect(find.text('Today'), findsOneWidget);
      expect(find.text('Anna Weber'), findsNWidgets(5),
          reason: 'on messages 2 to 5 (a deleted one keeps its sender) and in the quote of 5');
      expect(find.text('reception-01'), findsOneWidget, reason: 'only in the quote, not on own messages');
      expect(find.text('edited'), findsOneWidget);
      expect(find.text('Message deleted'), findsNWidgets(2));
      expect(find.text('The printer blinks orange'), findsNWidgets(2));
      expect(find.text('Restart it please'), findsOneWidget);
    });
  });

  test('a text takes its direction from its first letter', () {
    expect(ndTextDirection('The printer blinks orange'), TextDirection.ltr);
    expect(ndTextDirection('الطابعة لا تعمل'), TextDirection.rtl);
    expect(ndTextDirection('המדפסת לא עובדת'), TextDirection.rtl);
    expect(ndTextDirection('123 الطابعة HP'), TextDirection.rtl,
        reason: 'digits and signs before the first letter do not decide');
    expect(ndTextDirection('HP الطابعة'), TextDirection.ltr);
    expect(ndTextDirection('Übung'), TextDirection.ltr);
    expect(ndTextDirection('打印机'), TextDirection.ltr);
    expect(ndTextDirection('12:30 👍'), isNull, reason: 'no letter: follows the app');
    expect(ndTextDirection(''), isNull);
  });

  testWidgets('each message, quote and the field run in the direction of their own text', (tester) async {
    const arabic = 'الطابعة لا تعمل';
    await withChat(tester, (chat) async {
      chat.open(messages: [
        msg(1, text: arabic, from: me),
        {
          ...msg(2, text: 'Restart it please'),
          'reply_to': {'id': '1', 'from_name': 'reception-01', 'preview': arabic, 'deleted': false},
        },
      ]);
      await tester.pump();
      TextDirection? of(Finder f) => tester.widget<Text>(f).textDirection;
      Finder rich(String text) => find.byWidgetPredicate(
          (w) => w is Text && w.textSpan != null && w.textSpan!.toPlainText() == text);
      expect(of(rich(arabic)), TextDirection.rtl);
      expect(of(rich('Restart it please')), TextDirection.ltr);
      expect(of(find.byWidgetPredicate((w) => w is Text && w.data == arabic)), TextDirection.rtl,
          reason: 'the quote of message 1');

      await tester.enterText(find.byType(TextField), arabic);
      await tester.pump();
      expect(tester.widget<TextField>(find.byType(TextField)).textDirection, TextDirection.rtl);
      // The placeholder fades out; the picture waits for it.
      await tester.pump(const Duration(milliseconds: 300));
      await shot(tester, 'chat-text-direction', Brightness.light);
      await tester.enterText(find.byType(TextField), 'Thanks');
      await tester.pump();
      expect(tester.widget<TextField>(find.byType(TextField)).textDirection, TextDirection.ltr);
    });
  });

  testWidgets('Enter sends, Shift+Enter does not, Escape closes', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      await tester.tap(find.byType(TextField));
      await enter(tester, 'first line');
      await key(tester, LogicalKeyboardKey.enter, shift: true);
      expect(chat.server.last.of('send'), isEmpty);
      expect(find.text('first line'), findsOneWidget);
      await key(tester, LogicalKeyboardKey.enter);
      expect(chat.server.last.of('send').single['text'], 'first line');
      expect(find.widgetWithText(TextField, 'first line'), findsNothing);
      expect(find.text('Sending'), findsOneWidget);
      expect(chat.closed, 0);
      await key(tester, LogicalKeyboardKey.escape);
      expect(chat.closed, 1);
    });
  });

  testWidgets('the field takes several lines', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      final field = tester.widget<TextField>(find.byType(TextField));
      expect(field.maxLines, greaterThan(1));
      expect(field.keyboardType, TextInputType.multiline);
    });
  });

  testWidgets('Escape first stops a reply, then closes', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'Can you send a screenshot?')]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      expect(find.text('Replying to Anna Weber'), findsOneWidget);
      await enter(tester, 'here it is');
      await key(tester, LogicalKeyboardKey.escape);
      expect(find.text('Replying to Anna Weber'), findsNothing);
      expect(chat.closed, 0);
      await key(tester, LogicalKeyboardKey.enter);
      expect(chat.server.last.of('send').single.containsKey('reply_to'), isFalse);
      await key(tester, LogicalKeyboardKey.escape);
      expect(chat.closed, 1);
    });
  });

  testWidgets('replying to a message of files only names its first file', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        {...msg(1, text: ''), 'attachments': [file('error.png', 48213, picture: true)]},
      ]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      expect(find.text('Replying to Anna Weber'), findsOneWidget);
      expect(find.text('error.png'), findsOneWidget);
    });
  });

  testWidgets('replying to a picture shows its thumbnail beside the name', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        {...msg(1, text: ''), 'attachments': [file('error.png', 48213, picture: true)]},
      ]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      chat.actions.picturesAsked.clear();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      final banner = find.byKey(const ValueKey('nd-chat-compose-context'));
      expect(chat.actions.picturesAsked, ['error.png']);
      expect(find.descendant(of: banner, matching: find.byIcon(NdIcons.imageSearch)), findsOneWidget);
      expect(find.descendant(of: banner, matching: find.byIcon(NdIcons.description)), findsNothing);
    });
  });

  testWidgets('replying to a file shows a file icon before its name', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        {...msg(1, text: ''), 'attachments': [file('report.pdf', 48213)]},
      ]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      final banner = find.byKey(const ValueKey('nd-chat-compose-context'));
      expect(find.descendant(of: banner, matching: find.text('report.pdf')), findsOneWidget);
      expect(find.descendant(of: banner, matching: find.byIcon(NdIcons.description)), findsOneWidget);
    });
  });

  testWidgets('the edit banner quotes the message as it was and sits over the field only', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'The printer blinks orang', from: me)]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      final banner = find.byKey(const ValueKey('nd-chat-compose-context'));
      expect(find.descendant(of: banner, matching: find.text('Editing your message')), findsOneWidget);
      expect(find.descendant(of: banner, matching: find.text('The printer blinks orang')), findsOneWidget);
      final b = tester.getRect(banner);
      final f = tester.getRect(find.byType(TextField));
      final field = tester.getRect(find.ancestor(of: find.byType(TextField), matching: find.byType(Container)).first);
      expect(b.left, field.left);
      expect(b.right, field.right);
      expect(f.left, greaterThan(b.left));
    });
  });

  forBothThemes('the reply banner', (tester, b) async {
    await withChat(tester, size: const Size(520, 460), brightness: b, (chat) async {
      chat.actions.pictureBytes = base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAgAAAAICAIAAABLbSncAAAAf0lEQVR4nA3JIQFFMQhA0R/nhSAEGj1DAxpg0OiZNaDBzI31d+z5fYYYaiwjjDK2Mcbvc8RRZznhlLOd8ReBBBqsIIIKdjDxIpFEk5VEUslOJl800mizmmiq2c30i4Mc9LAOcajDPsx5McigwxpiqGEPMy8uctHLusSlLvsylz/iP3Ehai1tRwAAAABJRU5ErkJggg==');
      chat.open(helper: 'Anna Weber', messages: [
        {...msg(1, text: ''), 'attachments': [file('screenshot-2026-11-26-01-37-36.png', 48213, picture: true)]},
      ]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      await tester.runAsync(() => Future.delayed(const Duration(milliseconds: 50)));
      await tester.pump();
      expect(tester.takeException(), isNull);
      await shot(tester, 'chat-reply-banner', b);
    });
  });

  forBothThemes('the edit banner', (tester, b) async {
    await withChat(tester, size: const Size(520, 460), brightness: b, (chat) async {
      chat.open(helper: 'Anna Weber', messages: [msg(1, from: me, text: 'The printer blinks orang')]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      expect(tester.takeException(), isNull);
      await shot(tester, 'chat-edit-banner', b);
    });
  });

  testWidgets('a reply carries the message it answers', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'Can you send a screenshot?')]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply'));
      await tester.pumpAndSettle();
      await enter(tester, 'sure');
      await key(tester, LogicalKeyboardKey.enter);
      expect(chat.server.last.of('send').single['reply_to'], '1');
    });
  });

  testWidgets('own messages can be edited and deleted from their options', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'The printer blinks orang', from: me)]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      expect(find.text('Delete'), findsOneWidget);
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      expect(find.text('Editing your message'), findsOneWidget);
      await enter(tester, 'The printer blinks orange');
      await key(tester, LogicalKeyboardKey.enter);
      expect(chat.server.last.of('edit').single,
          {'type': 'edit', 'message_id': '1', 'text': 'The printer blinks orange'});
      expect(chat.server.last.of('send'), isEmpty);
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Delete'));
      await tester.pumpAndSettle();
      expect(find.text('Delete this message?'), findsOneWidget);
      await tester.tap(find.text('Delete').last);
      await tester.pumpAndSettle();
      expect(chat.server.last.of('delete').single, {'type': 'delete', 'message_id': '1'});
    });
  });

  testWidgets('staff messages offer reply and reactions but no edit or delete', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1)]);
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      expect(find.text('Reply'), findsOneWidget);
      expect(find.text('Edit'), findsNothing);
      expect(find.text('Delete'), findsNothing);
      await tester.tap(find.bySemanticsLabel('React 👍'));
      await tester.pumpAndSettle();
      expect(chat.server.last.of('react').single,
          {'type': 'react', 'message_id': '1', 'emoji': '👍', 'on': true});
    });
  });

  testWidgets('reactions show with their count, the own one marked, and a click takes it back', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        msg(1, reactions: {
          '👍': [me, anna]
        })
      ]);
      await tester.pump();
      expect(find.text('👍 2'), findsOneWidget);
      final chip = tester.getSemantics(find.bySemanticsLabel(RegExp('^👍 from')));
      expect(chip.hasFlag(SemanticsFlag.isSelected), isTrue);
      await tester.tap(find.text('👍 2'));
      await tester.pump();
      expect(chat.server.last.of('react').single['on'], isFalse);
    });
  });

  testWidgets('while not connected it says so, keeps the text and sends nothing', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      chat.server.last.drop();
      await tester.pump();
      expect(find.text('Not connected. What you write stays here until the chat is back.'), findsOneWidget);
      await enter(tester, 'still here');
      await key(tester, LogicalKeyboardKey.enter);
      expect(find.text('still here'), findsOneWidget);
      final send = tester.getSemantics(find.bySemanticsLabel('Send'));
      expect(send.hasFlag(SemanticsFlag.isEnabled), isFalse);
    });
  });

  testWidgets('a message that failed says not sent and sends again on a click', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      await enter(tester, 'hello');
      await key(tester, LogicalKeyboardKey.enter);
      final clientId = chat.server.last.of('send').single['client_id'];
      chat.serve({'type': 'error', 'code': 'failed', 'for': 'send', 'client_id': clientId});
      await tester.pump();
      expect(find.text('Not sent, try again'), findsOneWidget);
      await tester.tap(find.text('Not sent, try again'));
      await tester.pump();
      expect(chat.server.last.of('send'), hasLength(2));
      expect(find.text('Sending'), findsOneWidget);
    });
  });

  testWidgets('seen shows under the newest own message once staff read it', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, from: me), msg(2, from: me)]);
      await tester.pump();
      expect(find.text('Seen'), findsNothing);
      chat.serve({
        'type': 'read',
        'conversation_id': device,
        'reader': {'kind': 'user', 'id': '7'},
        'up_to': '2'
      });
      await tester.pump();
      expect(find.text('Seen'), findsOneWidget);
    });
  });

  testWidgets('typing shows the staff name for 4 seconds', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      chat.serve({'type': 'typing', 'conversation_id': device, 'from': anna});
      await tester.pump();
      expect(find.text('Anna Weber is typing'), findsOneWidget);
      await tester.pump(const Duration(seconds: 5));
      expect(find.text('Anna Weber is typing'), findsNothing);
    });
  });

  testWidgets('typing shows in the header, and the field has even room above and below', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(helper: 'Anna Weber');
      await tester.pump();
      final field = tester.getRect(find.ancestor(of: find.byType(TextField), matching: find.byType(Container)).first);
      final composer = tester.getRect(find.byKey(const ValueKey('nd-chat-composer')));
      expect(field.top - composer.top - 1, composer.bottom - field.bottom,
          reason: 'no empty line kept above the field (the top has the 1 px rule)');
      chat.serve({'type': 'typing', 'conversation_id': device, 'from': anna});
      await tester.pump();
      final title = tester.getRect(find.text('Chat with support'));
      final typing = tester.getRect(find.text('Anna Weber is typing'));
      expect(typing.top, greaterThanOrEqualTo(title.bottom));
      expect(typing.bottom, lessThan(composer.top - 100), reason: 'under the title, not by the field');
      expect(find.text('Anna Weber is helping you'), findsNothing);
      expect(tester.getRect(find.ancestor(of: find.byType(TextField), matching: find.byType(Container)).first), field);
      await tester.pump(const Duration(seconds: 5));
      expect(find.text('Anna Weber is helping you'), findsOneWidget);
    });
  });

  testWidgets('the buttons line up with the field and the messages beside them', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'Restart it please'), msg(2, text: 'rwar', from: me)]);
      await tester.pump();
      final field = tester.getRect(find.ancestor(of: find.byType(TextField), matching: find.byType(Container)).first);
      for (final label in ['Attach files', 'Send']) {
        final button = tester.getRect(find.bySemanticsLabel(label));
        expect(button.top, field.top, reason: '$label starts with the field');
        expect(button.bottom, field.bottom, reason: '$label ends with the field');
      }
      for (final text in ['Restart it please', 'rwar']) {
        final bubble = tester.getRect(find.ancestor(of: find.text(text), matching: find.byType(Container)).first);
        final row = find.ancestor(of: find.text(text), matching: find.byType(Row)).first;
        final button = tester.getRect(find.descendant(of: row, matching: find.bySemanticsLabel('Message options')));
        expect(button.center.dy, bubble.center.dy, reason: 'options of "$text" sit in the middle of the bubble');
        expect(min((button.left - bubble.right).abs(), (bubble.left - button.right).abs()), 4,
            reason: 'options of "$text" keep a gap to the bubble');
      }
    });
  });

  testWidgets('the options open as the app menu beside an own message, and a reaction closes it', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, text: 'The printer blinks orange', from: me)]);
      await tester.pump();
      final button = tester.getRect(find.bySemanticsLabel('Message options'));
      final bubble = tester.getRect(find.text('The printer blinks orange'));
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pump();
      for (final label in ['Reply', 'Edit', 'Delete']) {
        expect(find.widgetWithText(NdMenuItem, label), findsOneWidget, reason: label);
        expect(tester.getRect(find.text(label)).right, lessThan(bubble.left), reason: '$label is not over the message');
      }
      expect(tester.getRect(find.bySemanticsLabel('React 🙏')).right, lessThanOrEqualTo(button.right));
      await tester.tap(find.bySemanticsLabel('React 😂'));
      await tester.pump();
      expect(find.text('Reply'), findsNothing);
      expect(chat.server.last.of('react').single,
          {'type': 'react', 'message_id': '1', 'emoji': '😂', 'on': true});
    });
  });

  testWidgets('pictures open from a thumbnail; other files show name, size and download', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        {...msg(1, text: ''), 'attachments': [file('error.png', 48213, picture: true), file('report.pdf', 48213)]},
      ]);
      await tester.pump();
      expect(find.bySemanticsLabel('Open picture error.png'), findsOneWidget);
      expect(find.text('report.pdf'), findsOneWidget);
      expect(find.text('48 kB'), findsOneWidget);
      await tester.tap(find.bySemanticsLabel('Download report.pdf'));
      await tester.pump();
      expect(chat.actions.saved, hasLength(1));
      expect(find.text('Saved to /home/me/Downloads/report.pdf'), findsOneWidget);
    });
  });

  testWidgets('pictures that failed to load are asked for again after a reconnect', (tester) async {
    await withChat(tester, (chat) async {
      void open() {
        chat.open(messages: [
          {...msg(1, text: ''), 'attachments': [file('error.png', 48213, picture: true)]},
        ]);
        chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open', 'picture': 'v1'});
      }

      open();
      await tester.pump();
      await tester.pump();
      expect(chat.actions.picturesAsked, ['error.png']);
      expect(chat.actions.helperAsked, ['v1']);

      chat.actions.pictureBytes = chat.actions.helperBytes = base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC');
      for (var i = 0; i < 2; i++) {
        chat.server.last.drop();
        await tester.pump();
        await tester.pump(const Duration(seconds: 2));
        open();
        await tester.pump();
        await tester.pump();
      }
      expect(chat.actions.picturesAsked, ['error.png', 'error.png']);
      expect(chat.actions.helperAsked, ['v1', 'v1']);
      expect(find.byKey(const ValueKey('nd-avatar-picture')), findsOneWidget);
    });
  });

  testWidgets('a late failure retries the picture, reply and avatar once',
      (tester) async {
    await withChat(tester, (chat) async {
      void open() {
        chat.open(messages: [
          {
            ...msg(1, text: ''),
            'attachments': [file('error.png', 48213, picture: true)]
          },
        ]);
        chat.serve({
          'type': 'helper',
          'name': 'Anna Weber',
          'state': 'open',
          'picture': 'v1'
        });
      }

      final pending = Completer<Uint8List?>();
      chat.actions.pictureHold = pending;
      chat.actions.helperHold = Completer<void>();
      open();
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pump(const Duration(milliseconds: 400));
      await tester.tap(find.text('Reply'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 400));
      expect(chat.actions.picturesAsked, hasLength(2));
      chat.server.last.drop();
      await tester.pump();
      await tester.pump(const Duration(seconds: 2));
      open();
      await tester.pump();
      expect(chat.actions.picturesAsked, hasLength(2));
      chat.actions.pictureHold = null;
      pending.complete(null);
      chat.actions.helperHold!.complete();
      await tester.pump();
      await tester.pump();
      expect(chat.actions.helperAsked, ['v1', 'v1']);
      expect(chat.actions.picturesAsked, hasLength(4));
    });
  });

  testWidgets("a reconnect while the helper's picture loads starts no second download", (tester) async {
    await withChat(tester, (chat) async {
      void open() {
        chat.open();
        chat.serve({'type': 'helper', 'name': 'Anna Weber', 'state': 'open', 'picture': 'v1'});
      }

      chat.actions.helperHold = Completer<void>();
      chat.actions.helperBytes = base64Decode(
          'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC');
      open();
      await tester.pump();
      chat.server.last.drop();
      await tester.pump();
      await tester.pump(const Duration(seconds: 2));
      open();
      await tester.pump();
      await tester.pump();
      expect(chat.model.connections, 2);
      expect(chat.actions.helperAsked, ['v1']);
      chat.actions.helperHold!.complete();
      await tester.pump();
      await tester.pump();
      expect(find.byKey(const ValueKey('nd-avatar-picture')), findsOneWidget);
    });
  });

  testWidgets('http and https addresses are links and nothing else is', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [
        msg(1, text: 'See https://help.example.com/printer. Or **bold** <b>x</b> and ftp://x.example.com')
      ]);
      await tester.pump();
      final rich = tester
          .widgetList<RichText>(find.byType(RichText))
          .firstWhere((r) => r.text.toPlainText().contains('help.example'));
      final links = <TextSpan>[];
      rich.text.visitChildren((span) {
        if (span is TextSpan && span.recognizer != null) links.add(span);
        return true;
      });
      expect(links.map((s) => s.text), ['https://help.example.com/printer']);
      (links.single.recognizer as TapGestureRecognizer).onTap!();
      expect(chat.actions.opened.single.toString(), 'https://help.example.com/printer');
      expect(rich.text.toPlainText(), contains('**bold** <b>x</b>'));
    });
  });

  test('a link keeps the closing bracket it opens and leaves the sentence its own', () {
    List<String?> links(String text) => [
          for (final s in ndChatTextSpans(text, const TextStyle(), (_) {}))
            if (s is TextSpan && s.recognizer != null) s.text
        ];
    const page = 'https://en.wikipedia.org/wiki/Foo_(bar)';
    expect(links(page), [page]);
    expect(links('(see $page).'), [page]);
    expect(links('(see https://example.com/a)'), ['https://example.com/a']);
  });

  testWidgets('a file sent while the server starts says to try again in a moment', (tester) async {
    await withChat(tester, before: (chat) => chat.files.failWith = 503, (chat) async {
      chat.open();
      await tester.pump();
      chat.actions.picked.add([NdChatLocalFile('/tmp/shot.png', 2048)]);
      await tester.tap(find.bySemanticsLabel('Attach files'));
      await tester.pump();
      await tester.tap(find.byType(TextField));
      await key(tester, LogicalKeyboardKey.enter);
      await tester.pump();
      expect(find.text('Not sent: the server is starting. Try again in a moment.'), findsOneWidget);
      expect(find.text('Not sent, try again'), findsOneWidget);
    });
  });

  testWidgets('files are attached, checked against the limits and sent with the message', (tester) async {
    await withChat(tester, (chat) async {
      chat.open();
      await tester.pump();
      chat.actions.picked.add([for (var i = 0; i < 11; i++) NdChatLocalFile('/f$i.txt', 10)]);
      await tester.tap(find.bySemanticsLabel('Attach files'));
      await tester.pump();
      expect(find.text('You can send up to 10 files at once.'), findsOneWidget);
      chat.actions.picked.add([NdChatLocalFile('/tmp/shot.png', 2048)]);
      await tester.tap(find.bySemanticsLabel('Attach files'));
      await tester.pump();
      expect(find.text('shot.png (2 kB)'), findsOneWidget);
      await tester.tap(find.byType(TextField));
      await key(tester, LogicalKeyboardKey.enter);
      await tester.pump();
      expect(chat.server.last.of('send').single['attachments'], ['id-/tmp/shot.png']);
    });
  });

  testWidgets('files picked for a new message stay when an old one is edited', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1, from: me, text: 'Helo')]);
      await tester.pump();
      chat.actions.picked.add([NdChatLocalFile('/tmp/shot.png', 2048)]);
      await tester.tap(find.bySemanticsLabel('Attach files'));
      await tester.pump();
      await tester.tap(find.bySemanticsLabel('Message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      await enter(tester, 'Hello');
      await key(tester, LogicalKeyboardKey.enter);
      await tester.pump();
      expect(chat.server.last.of('edit').single['text'], 'Hello');
      expect(find.text('shot.png (2 kB)'), findsOneWidget);
    });
  });

  testWidgets('the buttons have labels for screen readers', (tester) async {
    await withChat(tester, (chat) async {
      chat.open(messages: [msg(1)]);
      await tester.pump();
      for (final label in ['Close chat', 'Attach files', 'Send', 'Message options']) {
        final node = tester.getSemantics(find.bySemanticsLabel(label));
        expect(node.hasFlag(SemanticsFlag.isButton), isTrue, reason: label);
      }
    });
  });

  testWidgets('a refused chat says it is not available and offers no field', (tester) async {
    await withChat(tester, (chat) async {
      chat.server.last.drop(403);
      await tester.pump();
      expect(find.text("Chat isn't available on this computer."), findsOneWidget);
      expect(find.byType(TextField), findsNothing);
    });
  });

  testWidgets('in German it speaks with du', (tester) async {
    await withChat(tester, lang: 'de', (chat) async {
      chat.open(messages: [msg(1, from: me)], helper: 'Anna Weber');
      chat.serve({
        'type': 'read',
        'conversation_id': device,
        'reader': {'kind': 'user', 'id': '7'},
        'up_to': '1'
      });
      await tester.pump();
      expect(find.text('Anna Weber hilft dir'), findsOneWidget);
      expect(find.text('Gesehen'), findsOneWidget);
      expect(find.text('Heute'), findsOneWidget);
      expect(find.text('Enter sendet, Umschalt+Enter fügt eine Zeile ein'), findsOneWidget);
      chat.server.last.drop();
      await tester.pump();
      expect(find.textContaining('Was du schreibst'), findsOneWidget);
    });
  });

  for (final size in [const Size(360, 480), const Size(472, 560)]) {
    testWidgets('fits a small window of ${size.width.toInt()} x ${size.height.toInt()}', (tester) async {
      await withChat(tester, size: size, (chat) async {
        chat.open(helper: 'Anna Weber', messages: [
          msg(1, text: 'A rather long message ' * 20, from: me),
          {...msg(2, text: 'x'), 'attachments': [file('a-very-long-file-name-of-a-report-for-the-printer.pdf', 5 << 20), file('shot.png', 1000, picture: true)]},
          {
            ...msg(3, text: 'ok'),
            'reply_to': {'id': '1', 'from_name': 'reception-01', 'preview': 'A rather long message ' * 6, 'deleted': false},
            'reactions': {'👍': [me], '❤️': [anna], '😂': [anna], '😮': [anna], '😢': [anna], '🙏': [anna]},
          },
        ]);
        chat.serve({'type': 'typing', 'conversation_id': device, 'from': {'kind': 'user', 'id': '9', 'name': 'Bartholomäus Wilhelmine-Oberhausen'}});
        await tester.pump();
        expect(tester.takeException(), isNull);
        await enter(tester, 'line\n' * 8);
        await tester.pump(const Duration(milliseconds: 300));
        expect(tester.takeException(), isNull);
        await shot(tester, 'chat-${size.width.toInt()}', Brightness.light);
      });
    });
  }

  group('Home entry', () {
    testWidgets('shows only once the server took the chat, with the count of new messages', (tester) async {
      final chat = Chat();
      var opened = 0;
      await pumpScreen(tester, NdChatEntry(model: chat.model, onOpen: () => opened++), size: const Size(400, 200));
      expect(find.text('Chat with support'), findsNothing);
      chat.open(messages: [msg(1), msg(2)], reads: [readOf(me, 0)]);
      await tester.pump();
      await tester.pump();
      expect(find.text('Chat with support'), findsOneWidget);
      expect(find.text('2 new'), findsOneWidget);
      expect(find.bySemanticsLabel('Chat with support, 2 new messages'), findsOneWidget);
      await tester.tap(find.text('Chat with support'));
      expect(opened, 1);
      chat.serve({
        'type': 'read',
        'conversation_id': device,
        'reader': {'kind': 'device', 'id': device},
        'up_to': '2'
      });
      await tester.pump();
      await tester.pump();
      expect(find.text('2 new'), findsNothing);
      chat.server.last.drop(404);
      await tester.pump();
      await tester.pump();
      expect(find.text('Chat with support'), findsNothing);
      await tester.pumpWidget(const SizedBox());
      chat.model.dispose();
    });

    testWidgets('a computer without chat shows no entry', (tester) async {
      final chat = Chat();
      await pumpScreen(tester, NdChatEntry(model: chat.model, onOpen: () {}), size: const Size(400, 200));
      chat.server.last.drop(kNdChatNoToken);
      await tester.pump();
      await tester.pump();
      expect(chat.model.availability, NdChatAvailability.off);
      expect(find.text('Chat with support'), findsNothing);
      await tester.pumpWidget(const SizedBox());
      chat.model.dispose();
    });
  });

  forBothThemes('a conversation as the person sees it', (tester, b) async {
    await withChat(tester, size: chatShotSize, brightness: b, (chat) async {
      await showConversation(tester, chat);
      expect(tester.takeException(), isNull);
      expect(find.text('Anna Weber is typing'), findsOneWidget);
      expect(find.text('Seen'), findsOneWidget);
      await shot(tester, 'chat-conversation', b);
    });
  });

  testWidgets(
      'older days and times read as the system writes them, in any app language',
      (tester) async {
    addTearDown(() => NdFormat.debugFormats = null);
    final at = DateTime(2026, 11, 3, 14, 3);
    // The time moves by the clock skew to the server, so only its shape
    // is fixed here: 12-hour with AM/PM, or 24-hour with two digits.
    final twelve = RegExp(r'^\d{1,2}:\d{2} [AP]M$');
    final twentyFour = RegExp(r'^\d{2}:\d{2}$');
    for (final (locale, lang, day, time) in [
      ('en_US', 'en', 'Nov 3, 2026', twelve),
      ('de', 'en', '03.11.2026', twentyFour),
      ('en_GB', 'de', '3 Nov 2026', twentyFour),
    ]) {
      NdFormat.debugFormats = NdFormats(locale);
      await withChat(tester, lang: lang, (chat) async {
        chat.open(messages: [
          msg(1,
              text: 'The printer blinks', createdAt: at.millisecondsSinceEpoch)
        ]);
        await tester.pump();
        expect(find.text(day), findsOneWidget, reason: '$locale, app in $lang');
        expect(
            find.byWidgetPredicate(
                (w) => w is Text && time.hasMatch(w.data ?? '')),
            findsOneWidget,
            reason: '$locale, app in $lang');
      });
    }
  });
}

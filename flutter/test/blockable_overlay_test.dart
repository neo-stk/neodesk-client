import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/common/widgets/overlay.dart';

// neodesk-client#580: with the chat window open over a session the "middle" is
// blocked, so the first click anywhere in the underlying layer only defocuses
// the chat (the catcher eats it). A toolbar that sits in the underlying layer
// therefore needs a second click. Putting the toolbar in the upper layer, above
// the catcher, lets its buttons act on the first click.
void main() {
  // Mirror FFI.applyFfi: an outside click while blocked unblocks the middle.
  BlockableOverlayState blocked() {
    final state = BlockableOverlayState();
    state.onMiddleBlockedClick = () => state.setMiddleBlocked(false);
    return state;
  }

  testWidgets('the first click on an underlying button is swallowed while blocked',
      (tester) async {
    final state = blocked();
    var taps = 0;
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: BlockableOverlay(
          state: state,
          underlying: Align(
            alignment: Alignment.topLeft,
            child: ElevatedButton(
                onPressed: () => taps++, child: const Text('button')),
          ),
        ),
      ),
    ));
    await tester.pumpAndSettle();

    state.setMiddleBlocked(true);
    await tester.pump();

    await tester.tap(find.text('button'), warnIfMissed: false);
    await tester.pump();
    expect(taps, 0, reason: 'first click eaten by the catcher');
    expect(state.middleBlocked.value, false, reason: 'that click unblocked');

    await tester.tap(find.text('button'));
    await tester.pump();
    expect(taps, 1, reason: 'second click reaches the button');
  });

  testWidgets('a button in the upper layer acts on the first click while blocked',
      (tester) async {
    final state = blocked();
    var taps = 0;
    final entry = OverlayEntry(
      builder: (_) => Align(
        alignment: Alignment.topLeft,
        child: ElevatedButton(
            onPressed: () => taps++, child: const Text('button')),
      ),
    );
    addTearDown(entry.remove);
    await tester.pumpWidget(MaterialApp(
      home: Scaffold(
        body: BlockableOverlay(
          state: state,
          underlying: const SizedBox.expand(),
          upperLayer: [entry],
        ),
      ),
    ));
    await tester.pumpAndSettle();

    state.setMiddleBlocked(true);
    await tester.pump();

    await tester.tap(find.text('button'));
    await tester.pump();
    expect(taps, 1, reason: 'the upper layer is above the catcher');
  });
}

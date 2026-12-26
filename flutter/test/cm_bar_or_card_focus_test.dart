import 'package:flutter/material.dart';
import 'package:flutter_hbb/desktop/pages/cm/cm_widgets.dart';
import 'package:flutter_test/flutter_test.dart';

// A stateful widget whose initState count shows whether it stayed mounted.
class _Probe extends StatefulWidget {
  const _Probe();
  @override
  State<_Probe> createState() => _ProbeState();
}

class _ProbeState extends State<_Probe> {
  static int inits = 0;
  @override
  void initState() {
    super.initState();
    inits++;
  }

  @override
  Widget build(BuildContext context) => const SizedBox.shrink();
}

void main() {
  // #517: the bar's chat and the card's chat share one focus node and text
  // field (chatModel). The card stays built while the bar shows, so its
  // timers and state carry on, but its chat's field must not be built then,
  // or it holds the node and keys typed in the bar's chat go nowhere.
  testWidgets(
      'one chat field is on the shared node per shape, and the card keeps its state',
      (tester) async {
    _ProbeState.inits = 0;
    final node = FocusNode();
    // The card: it stays mounted; its chat field is built only on screen.
    Widget cardBuilder(VoidCallback? collapse) => Column(children: [
          const _Probe(),
          Builder(
            builder: (ctx) => CmCardOnScreen.of(ctx)
                ? TextField(key: const Key('card-chat'), focusNode: node)
                : const SizedBox.shrink(),
          ),
        ]);
    Widget build(bool barAllowed, bool panelOpen) => MaterialApp(
          home: Scaffold(
            body: CmBarOrCard(
              barAllowed: barAllowed,
              panelOpen: panelOpen,
              bar: (_) =>
                  TextField(key: const Key('bar-chat'), focusNode: node),
              card: cardBuilder,
            ),
          ),
        );

    // The bar with its chat panel: the card is mounted (its probe is there)
    // but its chat field is left out, so only the bar's field is on the node.
    await tester.pumpWidget(build(true, true));
    expect(find.byKey(const Key('bar-chat')), findsOneWidget);
    // skipOffstage: false, or the offstage card's field (the bug) is skipped
    // and not seen; it must not be built at all, not merely hidden.
    expect(
        find.byKey(const Key('card-chat'), skipOffstage: false), findsNothing);
    expect(find.byType(TextField, skipOffstage: false), findsOneWidget);
    expect(_ProbeState.inits, 1, reason: 'the card is mounted');

    // Expanded to the card: now its chat field is the one on the node.
    await tester.pumpWidget(build(false, false));
    expect(find.byKey(const Key('card-chat')), findsOneWidget);
    expect(find.byKey(const Key('bar-chat')), findsNothing);
    expect(find.byType(TextField), findsOneWidget);

    // Fold and unfold: the card never left the tree, so its state is the one.
    await tester.pumpWidget(build(true, true));
    await tester.pumpWidget(build(false, false));
    expect(_ProbeState.inits, 1,
        reason: 'the card stayed mounted through folding and unfolding');
  });
}

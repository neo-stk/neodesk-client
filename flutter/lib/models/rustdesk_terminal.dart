import 'package:xterm/xterm.dart';

import 'input_modifier_utils.dart';

class RustDeskTerminal extends Terminal {
  RustDeskTerminal({super.maxLines});

  // xterm's own paste shortcut and the context-menu paste both land here.
  @override
  void paste(String text) {
    super.paste(bracketedPasteMode ? stripBracketedPasteMarkers(text) : text);
  }

  @override
  void eraseScrollbackOnly() {
    final scrollBack = buffer.scrollBack;
    if (scrollBack == 0) return;

    // Selection anchors require retained buffer lines to be reindexed.
    buffer.lines.remove(0, scrollBack);
  }
}

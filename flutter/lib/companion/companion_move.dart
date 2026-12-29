// Moving the installed Companion to another server on Windows: somebody
// opened the setup file of that server, which hands its invite to the service
// and opens the window with the link (src/onboard/companion_move.rs). The
// window asks about that invite, once, and about no other: a join link from a
// page or a mail only brings it to the front. The core asks for an
// administrator when it joins, and the old server stays until then.

import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter_hbb/onboarding/onboarding_flow.dart';

class CompanionMove {
  CompanionMove({
    required this.offered,
    required this.end,
    required this.join,
    required this.toFront,
    this.facts = JoinLinkFacts.read,
  });

  /// The invite of a link as the service remembers it, '' for any other.
  final Future<String> Function(String link) offered;

  /// The person said no: the service forgets the invite.
  final void Function(String invite) end;
  final void Function(String invite) join;
  final VoidCallback toFront;
  final Future<JoinLinkFacts> Function() facts;

  /// The link whose question is open.
  String? _asked;

  /// Another link that came while the question was open; the last one counts.
  String? _next;

  /// Opens a join link.
  Future<void> open(String link) async {
    if (_asked != null) {
      _next = link == _asked ? null : link;
      return;
    }
    _asked = link;
    try {
      final invite = await offered(link);
      if (invite.isEmpty) {
        toFront();
        return;
      }
      // The question names the server of the invite the service remembers
      await confirmOnboardingLink(invite, _join,
          facts: facts, onNo: () => end(invite));
    } finally {
      _asked = null;
      final next = _next;
      _next = null;
      if (next != null) unawaited(open(next));
    }
  }

  /// Another setup file may have taken its place while the question was open.
  Future<void> _join(String invite) async {
    if (await offered(invite) == invite) join(invite);
  }
}

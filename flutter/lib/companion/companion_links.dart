// The links of the Companion (neodesk://help, neodesk://chat,
// neodesk://tickets/<id>): the tray's entries and the notifications open
// the home window's areas with them. A join link asks its question only for
// the invite of a setup file (companion_move.dart). In Companion mode no
// other link does anything but bring the window to the front: no settings,
// no connections to other computers (common.dart urlLinkToCmdArgs).

/// True in the Companion's main window (main.dart runCompanionApp).
bool ndCompanionMode = false;

/// Opens a link's page, its authority and path without the scheme
/// ("tickets/24"); set by the Companion's window.
void Function(String page)? ndCompanionOpen;

/// Opens a join link (neodesk://join/...); set by the Companion's window.
void Function(String link)? ndCompanionJoin;

/// What a neodesk:// link of the Companion opens: its host and path,
/// "tickets/24" for neodesk://tickets/24.
String ndCompanionPage(Uri uri) =>
    [uri.authority, ...uri.pathSegments.where((s) => s.isNotEmpty)].join('/');

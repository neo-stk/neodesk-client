// "Share app activity with the server" and "Share idle time with the server"
// (Settings, Security): the options telemetry-activity-enabled and
// telemetry-idle-enabled. The app shares either only while its option is Y
// (src/telemetry.rs, src/idle_time.rs), so the switches show off until the
// person or the server's strategy turns them on.

const String kOptionShareAppActivity = 'telemetry-activity-enabled';
const String kOptionShareIdleTime = 'telemetry-idle-enabled';

/// Whose server the person's yes to idle time is for, or "moved" once a move
/// to another server ended it (src/idle_time.rs SERVER_OPTION).
const String kOptionIdleTimeServer = 'nd-idle-server';

/// Whether the switch shows on for the option's [value].
bool appActivityShownOn(String value) => value == 'Y';

/// What the switch stores.
String appActivityValue(bool on) => on ? 'Y' : 'N';

/// Whether the switch for idle time is off because the computer moved.
bool idleTimeEndedByMove({required String on, required String server}) =>
    !appActivityShownOn(on) && server == 'moved';

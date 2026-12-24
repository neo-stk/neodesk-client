on run {place_copy, cleanup, prefs_dir}

  -- prefs_dir: the person's settings folder as the app names it
  -- (sk.neode.NeoDesk-Desktop); root's has the same name
  set prefs_toml to quoted form of (prefs_dir & "/RustDesk.toml")
  set prefs2_toml to quoted form of (prefs_dir & "/RustDesk2.toml")
  set root_prefs_dir to quoted form of ("/var/root/Library/Preferences/" & (do shell script "basename " & quoted form of prefs_dir) & "/")

  set sh3 to "umask 077; mkdir -p " & root_prefs_dir & " && cp -n " & prefs_toml & " " & root_prefs_dir & ";"

  set sh4 to "cp -n " & prefs2_toml & " " & root_prefs_dir & ";"

  -- launchd removes the old service in its own time: starting the new one
  -- before it is gone fails without a word (neodesk#1222). Fails when no
  -- service runs in the end.
  set sh5 to "service=system/sk.neode.neodesk_service; plist=/Library/LaunchDaemons/sk.neode.neodesk_service.plist; if launchctl print $service >/dev/null 2>&1; then launchctl bootout $service 2>/dev/null || true; for _ in $(/usr/bin/seq 1 30); do launchctl print $service >/dev/null 2>&1 || break; sleep 1; done; fi; launchctl enable $service 2>/dev/null || true; launchctl bootstrap system $plist 2>/dev/null || launchctl load -w $plist 2>/dev/null || true; for _ in $(/usr/bin/seq 1 30); do if launchctl print $service 2>/dev/null | grep -Eq '^[[:space:]]*state = running[[:space:]]*$'; then exit 0; fi; sleep 1; done; echo 'The background service did not start' >&2; exit 1"

  -- place_copy: checks the app and writes the launchd files
  -- (service_copy.rs). cleanup, only after that: the bundles of the app's
  -- names before the rename, removed as root.
  set sh to sh3 & sh4 & place_copy & cleanup & sh5

  do shell script sh with prompt "ND_ADMIN_PROMPT" with administrator privileges
end run

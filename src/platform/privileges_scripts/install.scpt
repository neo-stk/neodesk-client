on run {place_copy, cleanup, prefs_dir}

  -- prefs_dir: the person's settings folder as the app names it
  -- (sk.neode.NeoDesk-Desktop); root's has the same name
  set prefs_toml to quoted form of (prefs_dir & "/RustDesk.toml")
  set prefs2_toml to quoted form of (prefs_dir & "/RustDesk2.toml")
  set root_prefs to "/var/root/Library/Preferences/" & (do shell script "basename " & quoted form of prefs_dir) & "/"
  set root_prefs_dir to quoted form of root_prefs

  set sh3 to "umask 077; mkdir -p " & root_prefs_dir & ";"

  -- The copies keep their owner. The service that place_copy puts there takes
  -- them over (settings_import.rs): the key and the settings from everybody,
  -- the password, the unlock PIN and the 2FA secret from an administrator.
  -- Whom an administrator allowed to manage this Mac isn't the person's to say.
  -- The app's name has a space, so the whole paths are quoted.
  set root_toml to quoted form of (root_prefs & "RustDesk.toml")
  set root_import to quoted form of (root_prefs & "RustDesk.import")
  set root2_toml to quoted form of (root_prefs & "RustDesk2.toml")
  set root2_import to quoted form of (root_prefs & "RustDesk2.import")
  set sh4 to "/bin/rm -f " & root_import & " " & root2_import & "; if [ ! -e " & root_toml & " ] && [ -e " & prefs_toml & " ]; then cp -p " & prefs_toml & " " & root_import & "; fi; if [ ! -e " & root2_toml & " ] && [ -e " & prefs2_toml & " ]; then cp -p " & prefs2_toml & " " & root2_import & "; fi;"
  set take_settings to quoted form of "/Library/Application Support/RustDesk/Applications/RustDesk.app/Contents/MacOS/service" & " --take-settings " & root_toml & " " & root2_toml & " || echo 'The settings of this account were not taken over' >&2; "

  -- launchd removes the old service in its own time: starting the new one
  -- before it is gone fails without a word (neodesk#1222). Fails when no
  -- service runs in the end.
  set sh5 to "service=system/sk.neode.neodesk_service; plist=/Library/LaunchDaemons/sk.neode.neodesk_service.plist; if launchctl print $service >/dev/null 2>&1; then launchctl bootout $service 2>/dev/null || true; for _ in $(/usr/bin/seq 1 30); do launchctl print $service >/dev/null 2>&1 || break; sleep 1; done; fi; launchctl enable $service 2>/dev/null || true; launchctl bootstrap system $plist 2>/dev/null || launchctl load -w $plist 2>/dev/null || true; for _ in $(/usr/bin/seq 1 30); do if launchctl print $service 2>/dev/null | grep -Eq '^[[:space:]]*state = running[[:space:]]*$'; then exit 0; fi; sleep 1; done; echo 'The background service did not start' >&2; exit 1"

  -- place_copy: checks the app and writes the launchd files
  -- (service_copy.rs). cleanup, only after that: the bundles of the app's
  -- names before the rename, removed as root.
  set sh to sh3 & sh4 & place_copy & take_settings & cleanup & sh5

  do shell script sh with prompt "ND_ADMIN_PROMPT" with administrator privileges
end run

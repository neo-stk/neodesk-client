on run {user, cur_pid, source_path, expected_sha256, signer, restore_copy, settle_copy}

  -- RustDesk in the app's bundle and executable is a template:
  -- correct_app_name() puts the app name in before osascript runs it. The
  -- launchd jobs and IPC sockets are named after the executable, neodesk.
  set agent_plist to "/Library/LaunchAgents/sk.neode.neodesk_server.plist"
  set daemon_plist to "/Library/LaunchDaemons/sk.neode.neodesk_service.plist"
  set app_bundle to "/Applications/RustDesk.app"
  set installed_info_q to quoted form of (app_bundle & "/Contents/Info.plist")
  set daemon_label to "sk.neode.neodesk_service"
  set daemon_socket to "/tmp/neodesk-service/ipc_service"
  set readiness_attempts to "30"
  set write_plist_attempts to "60"

  set source_path_q to quoted form of source_path
  set expected_sha256_q to quoted form of expected_sha256
  set daemon_plist_q to quoted form of daemon_plist
  set daemon_target_q to quoted form of ("system/" & daemon_label)
  set expected_app_name to "RustDesk"
  ND_DMG_TOOLS

  set check_source to "if [ -n " & expected_sha256_q & " ]; then test -f " & source_path_q & "; else test -d " & source_path_q & "; fi;"
  -- Rehash the root-owned copy in a clean environment before staging bytes.
  set prepare_verified to validate_candidate & "expected_bundle_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' " & installed_info_q & "); verified_dir=$(/usr/bin/mktemp -d /tmp/.neodeskupdate-verified.XXXXXX); /bin/chmod 0700 \"$verified_dir\"; verified_app=\"$verified_dir/RustDesk.app\"; dmg_attached=0; if [ -n " & expected_sha256_q & " ]; then verified_dmg=\"$verified_dir/update.dmg\"; /bin/cp " & source_path_q & " \"$verified_dmg\"; /usr/sbin/chown root:wheel \"$verified_dmg\"; /bin/chmod 0400 \"$verified_dmg\"; actual_sha256=$(/usr/bin/env -i /usr/bin/shasum -a 256 \"$verified_dmg\"); actual_sha256=${actual_sha256%% *}; if [ \"$actual_sha256\" != " & expected_sha256_q & " ]; then echo 'Update DMG SHA256 mismatch' >&2; exit 1; fi; dmg_mount=\"$verified_dir/mount\"; /bin/mkdir \"$dmg_mount\"; dmg_attached=1; " & attach_dmg & "; mounted_app=\"$dmg_mount/RustDesk.app\"; validate_candidate \"$mounted_app\"; /usr/bin/ditto \"$mounted_app\" \"$verified_app\"; " & detach_dmg & "; dmg_attached=0; /bin/rm -f \"$verified_dmg\"; else validate_candidate " & source_path_q & "; /usr/bin/ditto --noacl " & source_path_q & " \"$verified_app\"; fi; /bin/chmod -RN \"$verified_app\"; /usr/sbin/chown -hR root:wheel \"$verified_app\"; /bin/chmod -R go-w \"$verified_app\";"
  set validate_verified_app to check_signer & "validate_candidate \"$verified_app\";"
  set resolve_uid to "uid=$(id -u " & quoted form of user & ");"
  set unload_agent to "if [ -n \"$uid\" ]; then launchctl bootout gui/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl bootout user/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl unload " & quoted form of agent_plist & " || true; else launchctl unload " & quoted form of agent_plist & " || true; fi;"
  -- Not "unload -w": that also switches the service off for the next start of
  -- the Mac, and a power cut now would leave it so. launchd takes its time, and
  -- the new service doesn't start before the old one is gone.
  set unload_service to "launchctl bootout " & daemon_target_q & " 2>/dev/null || true; for _ in $(/usr/bin/seq 1 30); do launchctl print " & daemon_target_q & " >/dev/null 2>&1 || break; sleep 1; done;"
  set kill_others to "pids=$(pgrep -x 'RustDesk' | grep -vx " & cur_pid & " || true); if [ -n \"$pids\" ]; then echo \"$pids\" | xargs kill -9 || true; fi;"

  -- Update transaction:
  -- source -> root-owned verified_app -> .new -> installed app
  -- old installed app -> .old
  -- failure before transaction starts: clean temporary files; installed state is unchanged
  -- failure after transaction starts but before commit: restore app, plists, service, and agent
  -- failure after commit: keep the new app and report cleanup errors only
  set prepare_swap_paths to "temp_bundle=" & quoted form of app_bundle & ".new.$$; old_bundle=" & quoted form of app_bundle & ".old.$$;"
  set cleanup_swap_paths to "rm -rf \"$temp_bundle\" \"$old_bundle\";"
  set backup_plists to "daemon_plist_backup=\"$verified_dir/daemon.plist\"; agent_plist_backup=\"$verified_dir/agent.plist\"; daemon_plist_existed=0; agent_plist_existed=0; if [ -e " & daemon_plist_q & " ]; then cp -p " & daemon_plist_q & " \"$daemon_plist_backup\"; daemon_plist_existed=1; fi; if [ -e " & quoted form of agent_plist & " ]; then cp -p " & quoted form of agent_plist & " \"$agent_plist_backup\"; agent_plist_existed=1; fi;"
  set stage_bundle to "ditto \"$verified_app\" \"$temp_bundle\";"
  set protect_staged_bundle to "chown -R root:wheel \"$temp_bundle\"; chmod -R go-w \"$temp_bundle\"; (xattr -r -d com.apple.quarantine \"$temp_bundle\" || true);"
  set move_current_bundle to "if [ -e " & quoted form of app_bundle & " ]; then mv " & quoted form of app_bundle & " \"$old_bundle\"; bundle_backed_up=1; fi;"
  set install_staged_bundle to "mv \"$temp_bundle\" " & quoted form of app_bundle & "; bundle_swapped=1;"
  set rollback_bundle to "if [ \"${bundle_backed_up:-0}\" -eq 1 ]; then if [ ! -e \"$old_bundle\" ]; then rollback_status=1; elif ! rm -rf " & quoted form of app_bundle & "; then rollback_status=1; elif ! mv \"$old_bundle\" " & quoted form of app_bundle & "; then rollback_status=1; fi; elif [ \"${bundle_swapped:-0}\" -eq 1 ]; then rm -rf " & quoted form of app_bundle & " || rollback_status=1; fi;"
  set rollback_plists to "if [ \"${daemon_plist_existed:-0}\" -eq 1 ]; then cp -p \"$daemon_plist_backup\" " & daemon_plist_q & " || rollback_status=1; else rm -f " & daemon_plist_q & " || rollback_status=1; fi; if [ \"${agent_plist_existed:-0}\" -eq 1 ]; then cp -p \"$agent_plist_backup\" " & quoted form of agent_plist & " || rollback_status=1; else rm -f " & quoted form of agent_plist & " || rollback_status=1; fi;"

  -- The new release writes the launchd files and places the copy of itself
  -- that runs as root (service_copy.rs). It runs from the checked copy in
  -- root's own folder: root starts nothing from /Applications.
  set write_new_plists to "write_new_plists() { \"$verified_app/Contents/MacOS/service\" --write-plists & write_pid=$!; for _ in $(/usr/bin/seq 1 " & write_plist_attempts & "); do if ! kill -0 \"$write_pid\" 2>/dev/null; then wait \"$write_pid\"; return $?; fi; sleep 1; done; kill -TERM \"$write_pid\" 2>/dev/null || true; sleep 1; kill -KILL \"$write_pid\" 2>/dev/null || true; wait \"$write_pid\" 2>/dev/null || true; return 124; }; write_new_plists;"
  set load_service to "launchctl load -w " & daemon_plist_q & ";"
  set agent_label_cmd to "agent_label=$(basename " & quoted form of agent_plist & " .plist);"
  -- Agent load failure must trigger rollback; restoration remains best effort.
  set bootstrap_agent to "if [ -n \"$uid\" ]; then launchctl bootstrap gui/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl bootstrap user/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl load -w " & quoted form of agent_plist & "; else launchctl load -w " & quoted form of agent_plist & "; fi;"
  set kickstart_agent to "if [ -n \"$uid\" ]; then launchctl kickstart -k \"gui/$uid/$agent_label\" 2>/dev/null || launchctl kickstart -k \"user/$uid/$agent_label\" 2>/dev/null || true; fi;"
  set load_agent to agent_label_cmd & bootstrap_agent & kickstart_agent
  -- Registration can succeed before a job is ready; keep rollback until both IPC sockets are live.
  -- A stale socket still passes -S; inspect open sockets without triggering IPC authentication.
  set check_service to "service_info=$(launchctl print " & daemon_target_q & " 2>/dev/null || true); printf '%s\n' \"$service_info\" | grep -E '^[[:space:]]*state = running[[:space:]]*$' >/dev/null && [ -S " & quoted form of daemon_socket & " ] && /usr/sbin/lsof -a -U -- " & quoted form of daemon_socket & " >/dev/null"
  set check_agent to "agent_info=$(launchctl print \"gui/$uid/$agent_label\" 2>/dev/null || launchctl print \"user/$uid/$agent_label\" 2>/dev/null || launchctl print \"system/$agent_label\" 2>/dev/null || true); printf '%s\n' \"$agent_info\" | grep -E '^[[:space:]]*state = running[[:space:]]*$' >/dev/null && [ -S \"/tmp/neodesk-$uid/ipc\" ] && /usr/sbin/lsof -a -U -- \"/tmp/neodesk-$uid/ipc\" >/dev/null"
  set wait_for_service to "service_ready=0; for _ in $(/usr/bin/seq 1 " & readiness_attempts & "); do if " & check_service & "; then service_ready=1; break; fi; sleep 1; done; [ \"$service_ready\" -eq 1 ];"
  set wait_for_agent to "agent_ready=0; for _ in $(/usr/bin/seq 1 " & readiness_attempts & "); do if " & check_agent & "; then agent_ready=1; break; fi; sleep 1; done; [ \"$agent_ready\" -eq 1 ];"
  -- A service that ended again and again made room for the one before
  -- (service_copy.rs)
  set copy_stays to "[ ! -e " & quoted form of "/Library/Application Support/RustDesk/Applications/.refused" & " ]"
  set verify_readiness to check_service & " || exit 1;" & check_agent & " || exit 1;" & copy_stays & " || exit 1;"
  set restore_service to "launchctl load -w " & daemon_plist_q & " || rollback_status=1;"
  set restore_agent to "if [ -n \"$uid\" ]; then launchctl bootstrap gui/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl bootstrap user/$uid " & quoted form of agent_plist & " 2>/dev/null || launchctl load -w " & quoted form of agent_plist & " || rollback_status=1; else launchctl load -w " & quoted form of agent_plist & " || rollback_status=1; fi;"
  set rollback_update to "status=$?; trap - EXIT; set +e; cleanup_status=0; if [ \"${transaction_started:-0}\" -eq 1 ] && [ \"${transaction_committed:-0}\" -ne 1 ]; then rollback_status=0;" & unload_agent & unload_service & rollback_bundle & rollback_plists & "{ " & restore_copy & "; } || rollback_status=1;" & restore_service & restore_agent & "if [ \"$rollback_status\" -ne 0 ]; then status=1; fi; fi; if [ \"${rollback_status:-0}\" -eq 0 ]; then " & cleanup_verified & "fi; if [ \"$cleanup_status\" -ne 0 ] && [ \"${transaction_committed:-0}\" -ne 1 ]; then status=1; elif [ \"$cleanup_status\" -ne 0 ]; then echo 'UPDATE_CLEANUP_FAILED_AFTER_COMMIT'; fi; exit \"$status\";"
  -- A copy an earlier update left is not the one to go back to, except while
  -- the one that runs is on trial
  set forget_earlier_copy to "{ " & settle_copy & "; } || true;"
  set commit_update to "transaction_committed=1; { " & settle_copy & "; } || true; if ! rm -rf \"$old_bundle\"; then echo 'UPDATE_CLEANUP_FAILED_AFTER_COMMIT'; fi;"

  set sh to "set -e; transaction_started=0; transaction_committed=0; bundle_backed_up=0; bundle_swapped=0; trap " & quoted form of rollback_update & " EXIT;" & check_source & prepare_verified & validate_verified_app & resolve_uid & prepare_swap_paths & cleanup_swap_paths & backup_plists & stage_bundle & protect_staged_bundle & forget_earlier_copy & "transaction_started=1;" & unload_agent & unload_service & kill_others & move_current_bundle & install_staged_bundle & write_new_plists & load_service & wait_for_service & load_agent & wait_for_agent & verify_readiness & commit_update

  do shell script sh with prompt "ND_ADMIN_PROMPT" with administrator privileges
end run

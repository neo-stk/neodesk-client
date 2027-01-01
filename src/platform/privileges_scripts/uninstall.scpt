set sh1 to "launchctl unload -w /Library/LaunchDaemons/sk.neode.neodesk_service.plist;"
set sh2 to "/bin/rm /Library/LaunchDaemons/sk.neode.neodesk_service.plist;"
set sh3 to "/bin/rm /Library/LaunchAgents/sk.neode.neodesk_server.plist;"

-- Root starts nothing from /Applications: only the copy that ran as root
-- (service_copy.rs), or an app that is root's own
set copy_folder to quoted form of "/Library/Application Support/RustDesk/Applications"
set lift to "program=" & copy_folder & "/'RustDesk.app/Contents/MacOS/RustDesk'; if [ ! -x \"$program\" ] && [ \"$(/usr/bin/stat -f %u '/Applications/RustDesk.app' 2>/dev/null)\" = 0 ]; then program='/Applications/RustDesk.app/Contents/MacOS/RustDesk'; fi; if [ -x \"$program\" ]; then \"$program\" --lift-resource-rules keep-drive-log || true; \"$program\" --remove-fleet-resources || true; \"$program\" --purge-data-protection || true; fi;"
set remove_copy to "/bin/rm -rf " & copy_folder & " " & quoted form of "/Library/Application Support/RustDesk/service" & " " & quoted form of "/Library/Application Support/RustDesk/.service.new" & "; /bin/rmdir " & quoted form of "/Library/Application Support/RustDesk" & " 2>/dev/null || true;"
-- Without the service nothing manages this Mac any more
set sh4 to "ND_REMOVE_MANAGED_FILE"
set sh to sh1 & sh2 & sh3 & sh4 & lift & remove_copy
do shell script sh with prompt "ND_ADMIN_PROMPT" with administrator privileges

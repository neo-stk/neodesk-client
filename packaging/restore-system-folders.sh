# This is the one copy of the maintainer-script snippet that gives the
# system's folders back to root after an old one-line install left them owned
# by the build user (GHSA-fj22-xvv8-4863). It is pasted verbatim into every
# package's install script (deb postinst, rpm %post, pacman and AUR .install,
# NeoDesk Headless); scripts/validate_desktop_packaging.py checks the copies
# are equal to this file. Only what is still owned by uid 1001 or a "runner"
# account is given back, so ownership an administrator set on purpose stays. A
# package update runs on many computers by itself and touches nothing else.
# Directories only, never through a link, and a failure never stops the
# install. The folder, file and own lists are word for word the server's
# system_folders() (neodesk-server/console/onboard/scripts.go).
neodesk_restore_system_folders() {
	folders="/ /usr /usr/bin /usr/lib /usr/share /usr/share/applications /usr/share/fonts /usr/share/fonts/truetype /usr/share/icons /usr/share/icons/hicolor /usr/share/icons/hicolor/256x256 /usr/share/icons/hicolor/256x256/apps /usr/share/icons/hicolor/scalable /usr/share/icons/hicolor/scalable/apps /usr/share/polkit-1 /usr/share/polkit-1/actions"
	files="/usr/bin/neodesk /usr/share/applications/neodesk.desktop /usr/share/applications/neodesk-link.desktop /usr/share/icons/hicolor/256x256/apps/neodesk.png /usr/share/icons/hicolor/scalable/apps/neodesk.svg"
	own="/usr/share/neodesk /usr/lib/neodesk /usr/share/fonts/truetype/neodesk"
	mine="-uid 1001"
	runner_uid=$(id -u runner 2>/dev/null || true)
	[ -n "$runner_uid" ] && mine="$mine -o -uid $runner_uid"
	find $folders -maxdepth 0 -type d \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $files -maxdepth 0 \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	find $own \( $mine \) -exec chown -h root:root {} + 2>/dev/null || true
	if command -v restorecon >/dev/null 2>&1; then
		find $folders -maxdepth 0 -type d -exec restorecon -F {} + 2>/dev/null || true
		find $files -maxdepth 0 -exec restorecon -F {} + 2>/dev/null || true
		find $own -exec restorecon -F {} + 2>/dev/null || true
	fi
}

Name:       neodesk
Version:    1.5.0
Release:    0
Summary:    Remote desktop app for your own NeoDesk server
Summary(de): Remote-Desktop-App für deinen eigenen NeoDesk-Server
License:    AGPL-3.0-only
URL:        https://neode.sk
Vendor:     NeoDesk <security@neode.sk>
Requires:   gtk3 libxcb1 libXfixes3 alsa-utils libXtst6 libva2 gstreamer-plugins-base gstreamer-plugin-pipewire libxkbcommon-x11-0
Recommends: libayatana-appindicator3-1 xdotool libdrm.so.2()(64bit) libEGL.so.1()(64bit) libGLESv2.so.2()(64bit)
Provides:   libdesktop_drop_plugin.so()(64bit), libdesktop_multi_window_plugin.so()(64bit), libfile_selector_linux_plugin.so()(64bit), libflutter_custom_cursor_plugin.so()(64bit), libflutter_linux_gtk.so()(64bit), libscreen_retriever_plugin.so()(64bit), libtray_manager_plugin.so()(64bit), liburl_launcher_linux_plugin.so()(64bit), libwindow_manager_plugin.so()(64bit), libwindow_size_plugin.so()(64bit), libtexture_rgba_renderer_plugin.so()(64bit)
# libdrmtap is dlopen-ed by the root service only at a Wayland login screen, and falls back if it cannot
# load, so its own dependencies (newer glibc, EGL, libdrm) must not become requirements of the package.
%global __requires_exclude_from ^/usr/lib/neodesk/.*$
%global __provides_exclude_from ^/usr/lib/neodesk/.*$

# https://docs.fedoraproject.org/en-US/packaging-guidelines/Scriptlets/

%description
NeoDesk Desktop lets you connect to other computers and lets people you allow connect to this one, through your own NeoDesk server.

%description -l de
Mit NeoDesk Desktop verbindest du dich über deinen eigenen NeoDesk-Server mit anderen Computern, und Personen, denen du es erlaubst, können sich mit diesem Computer verbinden.

%prep
# we have no source, so nothing here

%build
# we have no source, so nothing here

# %global __python %{__python3}

%install

mkdir -p "%{buildroot}/usr/share/neodesk" && cp -r ${HBB}/flutter/build/linux/x64/release/bundle/* -t "%{buildroot}/usr/share/neodesk"
mkdir -p "%{buildroot}/usr/bin"
install -Dm 644 $HBB/res/neodesk.service -t "%{buildroot}/usr/share/neodesk/files"
install -Dm 644 $HBB/res/neodesk-isolation.service -t "%{buildroot}/usr/share/neodesk/files"
install -Dm 644 $HBB/res/neodesk.desktop -t "%{buildroot}/usr/share/neodesk/files"
install -Dm 644 $HBB/res/neodesk-link.desktop -t "%{buildroot}/usr/share/neodesk/files"
install -Dm 644 $HBB/res/128x128@2x.png "%{buildroot}/usr/share/icons/hicolor/256x256/apps/neodesk.png"
install -Dm 644 $HBB/res/scalable.svg "%{buildroot}/usr/share/icons/hicolor/scalable/apps/neodesk.svg"
install -Dm 644 $HBB/res/marker-font/NeoDeskMarker.ttf "%{buildroot}/usr/share/fonts/truetype/neodesk/NeoDeskMarker.ttf"
mkdir -p "%{buildroot}/usr/lib/neodesk"
so=$(find "${DRMTAP_PREBUILT_DIR:-${HBB}/third_party/libdrmtap/build-pkg}" -maxdepth 1 -type f -name 'libdrmtap.so.0.*' 2>/dev/null || true)
if [ -n "$so" ]; then install -Dm 755 "$so" -t "%{buildroot}/usr/lib/neodesk"; ln -s "$(basename "$so")" "%{buildroot}/usr/lib/neodesk/libdrmtap.so.0"; install -Dm 644 "$(dirname "$so")/../LICENSE" "%{buildroot}/usr/lib/neodesk/LICENSE.libdrmtap"; fi

%files
/usr/share/neodesk/*
/usr/lib/neodesk
/usr/share/neodesk/files/neodesk.service
/usr/share/neodesk/files/neodesk-isolation.service
/usr/share/icons/hicolor/256x256/apps/neodesk.png
/usr/share/icons/hicolor/scalable/apps/neodesk.svg
%dir /usr/share/fonts/truetype/neodesk
/usr/share/fonts/truetype/neodesk/NeoDeskMarker.ttf
/usr/share/neodesk/files/neodesk.desktop
/usr/share/neodesk/files/neodesk-link.desktop

%changelog
# let's skip this for now

%pre
# can do something for centos7
case "$1" in
  1)
    # for install
  ;;
  2)
    # for upgrade
    systemctl stop neodesk >/dev/null 2>&1 || :
  ;;
esac

%post
# One copy of packaging/restore-system-folders.sh (GHSA-fj22-xvv8-4863),
# checked equal by scripts/validate_desktop_packaging.py.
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
neodesk_restore_system_folders
# Where packages keep their units. The copy older packages left in /etc
# would override it, and its enable link would point at nothing.
if [ -f /etc/systemd/system/neodesk.service ]; then
  systemctl disable neodesk >/dev/null 2>&1 || :
  rm -f /etc/systemd/system/neodesk.service
fi
mkdir -p /usr/lib/systemd/system
cp /usr/share/neodesk/files/neodesk.service /usr/lib/systemd/system/neodesk.service
# The isolation unit reapplies a managed desktop's isolation before the
# network at boot; it does nothing and adds no delay while not isolated.
cp /usr/share/neodesk/files/neodesk-isolation.service /usr/lib/systemd/system/neodesk-isolation.service
cp /usr/share/neodesk/files/neodesk.desktop /usr/share/applications/
cp /usr/share/neodesk/files/neodesk-link.desktop /usr/share/applications/
ln -sf /usr/share/neodesk/neodesk /usr/bin/neodesk
# $1 is how many versions are installed now: 1 on a new install. A new install
# starts unmanaged: --new-install removes a leftover Desktop managed file and
# service key and writes the server's rights away, so a leftover server can't
# manage this fresh install or let the old server in from the first start. An
# upgrade keeps them.
if [ "$1" = 1 ]; then
  /usr/bin/neodesk --new-install || { failed="neodesk: the new install was not noted, it counts as an update"; echo "$failed" >&2; logger -t neodesk "$failed" >/dev/null 2>&1 || :; }
fi
systemctl daemon-reload >/dev/null 2>&1 || :
systemctl enable neodesk >/dev/null 2>&1 || :
systemctl start neodesk >/dev/null 2>&1 || :
update-desktop-database >/dev/null 2>&1 || :
fc-cache >/dev/null 2>&1 || :

%preun
case "$1" in
  0)
    # for uninstall
    systemctl stop neodesk >/dev/null 2>&1 || :
    /usr/bin/neodesk --lift-resource-rules || :
    /usr/bin/neodesk --remove-fleet-resources || :
    # Removes the kept Data protection rules and the event queue (#1464).
    /usr/bin/neodesk --purge-data-protection || :
    systemctl disable neodesk >/dev/null 2>&1 || :
    rm -f /usr/lib/systemd/system/neodesk.service /etc/systemd/system/neodesk.service
    systemctl daemon-reload >/dev/null 2>&1 || :
    systemctl reset-failed neodesk >/dev/null 2>&1 || :
  ;;
  1)
    # for upgrade
  ;;
esac

%postun
case "$1" in
  0)
    # for uninstall
    rm /usr/bin/neodesk || true
            rmdir /usr/share/neodesk || true
    rm /usr/share/applications/neodesk.desktop || true
    rm /usr/share/applications/neodesk-link.desktop || true
    # A managed join (sudo neodesk --join) leaves two files in /etc/neodesk.
    # Delete the install file only when it is this Desktop's own
    # (product=desktop), never a Headless file; the service key is Desktop's
    # alone. Not the folder (install-kind and a Headless file may be there).
    # An upgrade (case 1) keeps them.
    if grep -qi '^product=desktop$' /etc/neodesk/neodesk-install.txt 2>/dev/null; then
      rm -f /etc/neodesk/neodesk-install.txt || true
    fi
    rm -f /etc/neodesk/service-key || true
    rmdir /etc/neodesk 2>/dev/null || true
    # Lift the isolation when no NeoDesk product is left, so the computer gets
    # its network back at once and after a restart. This runs only when neither
    # binary is present (Headless and Desktop share the table and the boot
    # script). A switch between the two lifts it here, and the server sets it
    # again once the new service is joined and approved; a later uninstall of
    # the gone product does not touch the installed one. Safe with the service
    # dead, nft missing, or the table already gone. An upgrade (case 1) keeps it.
    if [ ! -x /usr/share/neodesk/neodesk ] && [ ! -x /usr/bin/neodesk ]; then
      command -v nft >/dev/null 2>&1 && nft delete table inet neodesk_isolation 2>/dev/null || true
      rm -f /var/lib/neodesk-isolation/isolation.nft || true
      rmdir /var/lib/neodesk-isolation 2>/dev/null || true
      systemctl disable neodesk-isolation >/dev/null 2>&1 || true
      rm -f /usr/lib/systemd/system/neodesk-isolation.service || true
      systemctl daemon-reload >/dev/null 2>&1 || true
    fi
    update-desktop-database >/dev/null 2>&1 || :
    fc-cache >/dev/null 2>&1 || :
  ;;
  1)
    # for upgrade
          ;;
esac

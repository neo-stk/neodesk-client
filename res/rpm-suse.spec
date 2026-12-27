Name:       neodesk
Version:    1.1.9
Release:    0
Summary:    Remote desktop app for your own NeoDesk server
Summary(de): Remote-Desktop-App für deinen eigenen NeoDesk-Server
License:    AGPL-3.0-only
URL:        https://neode.sk
Vendor:     NeoDesk <security@neode.sk>
Requires:   gtk3 libxcb1 libXfixes3 alsa-utils libXtst6 libva2 gstreamer-plugins-base gstreamer-plugin-pipewire libxkbcommon-x11-0
Recommends: libayatana-appindicator3-1 xdotool

# https://docs.fedoraproject.org/en-US/packaging-guidelines/Scriptlets/

%description
NeoDesk Desktop lets you connect to other computers and lets people you allow connect to this one, through your own NeoDesk server.

%description -l de
Mit NeoDesk Desktop verbindest du dich über deinen eigenen NeoDesk-Server mit anderen Computern, und Personen, denen du es erlaubst, können sich mit diesem Computer verbinden.

%prep
# we have no source, so nothing here

%build
# we have no source, so nothing here

%global __python %{__python3}

%install
mkdir -p %{buildroot}/usr/bin/
mkdir -p %{buildroot}/usr/share/neodesk/
mkdir -p %{buildroot}/usr/share/neodesk/files/
mkdir -p %{buildroot}/usr/share/icons/hicolor/256x256/apps/
mkdir -p %{buildroot}/usr/share/icons/hicolor/scalable/apps/
install -m 755 $HBB/target/release/rustdesk %{buildroot}/usr/bin/neodesk
install $HBB/libsciter-gtk.so %{buildroot}/usr/share/neodesk/libsciter-gtk.so
install $HBB/res/neodesk.service %{buildroot}/usr/share/neodesk/files/
install $HBB/res/128x128@2x.png %{buildroot}/usr/share/icons/hicolor/256x256/apps/neodesk.png
install $HBB/res/scalable.svg %{buildroot}/usr/share/icons/hicolor/scalable/apps/neodesk.svg
install -Dm 644 $HBB/res/marker-font/NeoDeskMarker.ttf "%{buildroot}/usr/share/fonts/truetype/neodesk/NeoDeskMarker.ttf"
install $HBB/res/neodesk.desktop %{buildroot}/usr/share/neodesk/files/
install $HBB/res/neodesk-link.desktop %{buildroot}/usr/share/neodesk/files/

%files
/usr/bin/neodesk
/usr/share/neodesk/libsciter-gtk.so
/usr/share/neodesk/files/neodesk.service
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
# Where packages keep their units. The copy older packages left in /etc
# would override it, and its enable link would point at nothing.
if [ -f /etc/systemd/system/neodesk.service ]; then
  systemctl disable neodesk >/dev/null 2>&1 || :
  rm -f /etc/systemd/system/neodesk.service
fi
mkdir -p /usr/lib/systemd/system
cp /usr/share/neodesk/files/neodesk.service /usr/lib/systemd/system/neodesk.service
cp /usr/share/neodesk/files/neodesk.desktop /usr/share/applications/
cp /usr/share/neodesk/files/neodesk-link.desktop /usr/share/applications/
# $1 is how many versions are installed now: 1 on a new install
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
    rm /usr/share/applications/neodesk.desktop || true
    rm /usr/share/applications/neodesk-link.desktop || true
    update-desktop-database >/dev/null 2>&1 || :
    fc-cache >/dev/null 2>&1 || :
  ;;
  1)
    # for upgrade
  ;;
esac

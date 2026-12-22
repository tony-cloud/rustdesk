Name:       tcdesk
Version:    1.5.11
Release:    0
Summary:    RPM package
License:    GPL-3.0
URL:        https://rustdesk.com
Vendor:     TonyCloud
Requires:   gtk3 libxcb libXfixes alsa-lib libva2 gstreamer1-plugins-base
Recommends: libayatana-appindicator-gtk3 libxdo

# https://docs.fedoraproject.org/en-US/packaging-guidelines/Scriptlets/

%description
The best open-source remote desktop client software, written in Rust.

%prep
# we have no source, so nothing here

%build
# we have no source, so nothing here

%global __python %{__python3}

%install
mkdir -p %{buildroot}/usr/bin/
mkdir -p %{buildroot}/usr/share/tcdesk/
mkdir -p %{buildroot}/usr/share/tcdesk/files/
mkdir -p %{buildroot}/usr/share/icons/hicolor/256x256/apps/
mkdir -p %{buildroot}/usr/share/icons/hicolor/scalable/apps/
install -m 755 $HBB/target/release/rustdesk %{buildroot}/usr/bin/tcdesk
ln -s ../../bin/tcdesk %{buildroot}/usr/share/tcdesk/tcdesk
install $HBB/libsciter-gtk.so %{buildroot}/usr/share/tcdesk/libsciter-gtk.so
install $HBB/res/tcdesk.service %{buildroot}/usr/share/tcdesk/files/
install $HBB/res/128x128@2x.png %{buildroot}/usr/share/icons/hicolor/256x256/apps/tcdesk.png
install $HBB/res/scalable.svg %{buildroot}/usr/share/icons/hicolor/scalable/apps/tcdesk.svg
install $HBB/res/tcdesk.desktop %{buildroot}/usr/share/tcdesk/files/
install $HBB/res/tcdesk-link.desktop %{buildroot}/usr/share/tcdesk/files/

%files
/usr/bin/tcdesk
/usr/share/tcdesk/tcdesk
/usr/share/tcdesk/libsciter-gtk.so
/usr/share/tcdesk/files/tcdesk.service
/usr/share/icons/hicolor/256x256/apps/tcdesk.png
/usr/share/icons/hicolor/scalable/apps/tcdesk.svg
/usr/share/tcdesk/files/tcdesk.desktop
/usr/share/tcdesk/files/tcdesk-link.desktop
/usr/share/tcdesk/files/__pycache__/*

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
    systemctl stop tcdesk || true
  ;;
esac

%post
cp /usr/share/tcdesk/files/tcdesk.service /etc/systemd/system/tcdesk.service
cp /usr/share/tcdesk/files/tcdesk.desktop /usr/share/applications/
cp /usr/share/tcdesk/files/tcdesk-link.desktop /usr/share/applications/
systemctl daemon-reload
if [ "$1" = 1 ]; then
    systemctl enable tcdesk
fi
if systemctl is-enabled --quiet tcdesk; then
    systemctl start tcdesk
fi
update-desktop-database

%preun
case "$1" in
  0)
    # for uninstall
    systemctl stop tcdesk || true
    systemctl disable tcdesk || true
    rm /etc/systemd/system/tcdesk.service || true
  ;;
  1)
    # for upgrade
  ;;
esac

%postun
case "$1" in
  0)
    # for uninstall
    rm /usr/share/applications/tcdesk.desktop || true
    rm /usr/share/applications/tcdesk-link.desktop || true
    update-desktop-database
  ;;
  1)
    # for upgrade
  ;;
esac

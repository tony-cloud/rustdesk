Name:       tcdesk
Version:    1.5.11
Release:    0
Summary:    RPM package
License:    GPL-3.0
URL:        https://rustdesk.com
Vendor:     TonyCloud
Requires:   gtk3 libxcb1 libXfixes3 alsa-utils libXtst6 libva2 gstreamer-plugins-base gstreamer-plugin-pipewire
Recommends: libayatana-appindicator3-1 xdotool libdrm.so.2()(64bit) libEGL.so.1()(64bit) libGLESv2.so.2()(64bit)
Provides:   libdesktop_drop_plugin.so()(64bit), libdesktop_multi_window_plugin.so()(64bit), libfile_selector_linux_plugin.so()(64bit), libflutter_custom_cursor_plugin.so()(64bit), libflutter_linux_gtk.so()(64bit), libscreen_retriever_plugin.so()(64bit), libtray_manager_plugin.so()(64bit), liburl_launcher_linux_plugin.so()(64bit), libwindow_manager_plugin.so()(64bit), libwindow_size_plugin.so()(64bit), libtexture_rgba_renderer_plugin.so()(64bit)
# libdrmtap is dlopen-ed by the root service only when DRM capture is on, and falls back if it cannot
# load, so its own dependencies (newer glibc, EGL, libdrm) must not become requirements of the package.
%global __requires_exclude_from ^/usr/lib/tcdesk/.*$
%global __provides_exclude_from ^/usr/lib/tcdesk/.*$

# https://docs.fedoraproject.org/en-US/packaging-guidelines/Scriptlets/

%description
The best open-source remote desktop client software, written in Rust.

%prep
# we have no source, so nothing here

%build
# we have no source, so nothing here

# %global __python %{__python3}

%install

mkdir -p "%{buildroot}/usr/share/tcdesk" && cp -r ${HBB}/flutter/build/linux/x64/release/bundle/* -t "%{buildroot}/usr/share/tcdesk"
mkdir -p "%{buildroot}/usr/bin"
install -Dm 644 $HBB/res/tcdesk.service -t "%{buildroot}/usr/share/tcdesk/files"
install -Dm 644 $HBB/res/tcdesk.desktop -t "%{buildroot}/usr/share/tcdesk/files"
install -Dm 644 $HBB/res/tcdesk-link.desktop -t "%{buildroot}/usr/share/tcdesk/files"
install -Dm 644 $HBB/res/128x128@2x.png "%{buildroot}/usr/share/icons/hicolor/256x256/apps/tcdesk.png"
install -Dm 644 $HBB/res/scalable.svg "%{buildroot}/usr/share/icons/hicolor/scalable/apps/tcdesk.svg"
mkdir -p "%{buildroot}/usr/lib/tcdesk"
so=$(find "${DRMTAP_PREBUILT_DIR:-${HBB}/third_party/libdrmtap/build-pkg}" -maxdepth 1 -type f -name 'libdrmtap.so.0.*' 2>/dev/null || true)
if [ -n "$so" ]; then install -Dm 755 "$so" -t "%{buildroot}/usr/lib/tcdesk"; ln -s "$(basename "$so")" "%{buildroot}/usr/lib/tcdesk/libdrmtap.so.0"; fi

%files
/usr/share/tcdesk/*
/usr/lib/tcdesk
/usr/share/tcdesk/files/tcdesk.service
/usr/share/icons/hicolor/256x256/apps/tcdesk.png
/usr/share/icons/hicolor/scalable/apps/tcdesk.svg
/usr/share/tcdesk/files/tcdesk.desktop
/usr/share/tcdesk/files/tcdesk-link.desktop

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
ln -sf /usr/share/tcdesk/tcdesk /usr/bin/tcdesk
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
    rm /usr/bin/tcdesk || true
    rmdir /usr/lib/tcdesk || true
    rmdir /usr/local/tcdesk || true
    rmdir /usr/share/tcdesk || true
    rm /usr/share/applications/tcdesk.desktop || true
    rm /usr/share/applications/tcdesk-link.desktop || true
    update-desktop-database
  ;;
  1)
    # for upgrade
    rmdir /usr/lib/tcdesk || true
    rmdir /usr/local/tcdesk || true
  ;;
esac

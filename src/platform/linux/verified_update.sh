# Embedded in the desktop client. Both probes and the privileged transaction
# use the same package and service checks. Only the package bytes cross stdin.
set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin LC_ALL=C
cd /
unit=tcdesk.service
exe=/usr/share/tcdesk/tcdesk
flutter=/usr/share/tcdesk/lib/libflutter_linux_gtk.so
sciter=/usr/share/tcdesk/libsciter-gtk.so

service_state() {
    state=$(/usr/bin/systemctl show -p LoadState -p ActiveState -p UnitFileState "$unit") || [ "$?" = 4 ] || exit 1
    load= active= enabled=
    while IFS='=' read -r key value; do
        case "$key" in
            LoadState) load=$value ;;
            ActiveState) active=$value ;;
            UnitFileState) enabled=$value ;;
        esac
    done <<EOF
$state
EOF
    case "$load:$active:$enabled" in
        loaded:active:enabled|loaded:active:disabled|loaded:inactive:enabled|loaded:inactive:disabled) ;;
        not-found:inactive:) enabled=disabled ;;
        *) exit 1 ;;
    esac
}

service_state
if [ "$1" = host ]; then
    [ "$active" = inactive ]
    exit
fi

arch=$2 ui=$3 current=$4
case "$arch:$ui" in
    x86_64:flutter|x86_64:sciter) deb_arch=amd64 ;;
    aarch64:flutter) deb_arch=arm64 ;;
    armv7:sciter) deb_arch=armhf ;;
    *) exit 1 ;;
esac

# A package database can be present on another distribution. Require exactly
# one owner of the running executable, including on machines with both tools.
owner() {
    count=0
    if deb=$(/usr/bin/dpkg-query -S "$exe" 2>/dev/null); then
        [ "$deb" = "tcdesk: $exe" ] || [ "$deb" = "tcdesk:$deb_arch: $exe" ] || exit 1
        kind=deb count=$((count+1))
    fi
    if rpm=$(/usr/bin/rpm -qf --qf '%{NAME}\n' "$exe" 2>/dev/null); then
        [ "$rpm" = tcdesk ] || exit 1
        kind=rpm count=$((count+1))
    fi
    if pac=$(/usr/bin/pacman -Qoq "$exe" 2>/dev/null); then
        [ "$pac" = tcdesk ] || exit 1
        kind=arch count=$((count+1))
    fi
    [ "$count" = 1 ]
}

check_files() {
    printf '%s\n' "$files" | /usr/bin/grep -Fxq "$exe"
    case "$files" in *'/usr/share/doc/tcdesk/rkmpp-sources'*) exit 1 ;; esac
    if [ "$ui" = flutter ]; then
        printf '%s\n' "$files" | /usr/bin/grep -Fxq "$flutter"
        case "$files" in *"$sciter"*) exit 1 ;; esac
    else
        [ "$kind" = deb ]
        printf '%s\n' "$files" | /usr/bin/grep -Fxq "$sciter"
        case "$files" in *"$flutter"*) exit 1 ;; esac
    fi
}

# The two RPM variants share name, architecture and version.
rpm_variant() {
    variant=$(printf '%s\n' "$requires" | /usr/bin/grep -Ex 'libxcb1?')
    case "$variant" in
        libxcb1) variant=-suse manager=/usr/bin/zypper ;;
        libxcb) variant= manager=/usr/bin/dnf ;;
        *) exit 1 ;;
    esac
    suffix=".$arch$variant.rpm"
}

check_release() {
    release=${identity#"tcdesk $1-"}
    release=${release%" $arch"}
    [ "$identity" = "tcdesk $1-$release $arch" ]
    case "$release" in ''|*[!0-9]*) exit 1 ;; esac
    [ -z "$2" ] || [ "$release" = "$2" ]
}

rpm_format='%{NAME} %{VERSION}-%{RELEASE} %{ARCH}\n'
arch_identity() {
    info=$(/usr/bin/pacman "$@")
    identity=$(printf '%s\n' "$info" | /usr/bin/awk '/^Name +:/ {n=$3} /^Version +:/ {v=$3} /^Architecture +:/ {print n,v,$3}')
}

installed() {
    owner
    [ -x "$exe" ]
    case "$kind" in
        deb)
            [ "$(/usr/bin/dpkg-query -W -f='${db:Status-Status} ${Package} ${Version} ${Architecture}' tcdesk)" = "installed tcdesk $1 $deb_arch" ]
            files=$(/usr/bin/dpkg-query -L tcdesk)
            suffix=$arch.deb
            if [ "$ui" = sciter ]; then suffix=$arch-sciter.deb; fi
            manager=/usr/bin/apt-get ;;
        rpm)
            identity=$(/usr/bin/rpm -q --qf "$rpm_format" tcdesk)
            check_release "$1" "$2"
            files=$(/usr/bin/rpm -ql tcdesk)
            requires=$(/usr/bin/rpm -q --requires tcdesk)
            rpm_variant ;;
        arch)
            [ "$arch" = x86_64 ]
            arch_identity -Qi tcdesk
            check_release "$1" "$2"
            files=$(/usr/bin/pacman -Qlq tcdesk)
            suffix=-x86_64.pkg.tar.zst
            manager=/usr/bin/pacman ;;
    esac
    check_files
    [ -x "$manager" ] && [ -x /usr/bin/pkexec ] || exit 1
}

installed "$current" ''
if [ "$1" = probe ]; then
    printf '%s\n' "$suffix"
    exit
fi

[ "$1" = install ] && [ "$suffix" = "$5" ] && [ "$(/usr/bin/id -u)" = 0 ] || exit 1
version=$6 hash=$7 build=$8
dir=$(/usr/bin/mktemp -d /var/tmp/tcdesk-update.XXXXXXXXXX)
restore=no
finish() {
    result=$?
    trap - EXIT HUP INT TERM
    set +e
    /usr/bin/rm -rf "$dir" || result=1
    if [ "$restore" = yes ]; then
        /usr/bin/systemctl daemon-reload || result=1
        if [ "$was_enabled" = enabled ]; then action=enable; else action=disable; fi
        /usr/bin/systemctl "$action" "$unit" || result=1
        if [ "$was_active" = active ]; then action=start; else action=stop; fi
        /usr/bin/systemctl "$action" "$unit" || result=1
        set -e
        service_state
        [ "$active:$enabled" = "$was_active:$was_enabled" ] || result=1
    fi
    exit "$result"
}
trap finish EXIT
trap 'exit 1' HUP INT TERM
pkg="$dir/tcdesk-$version-$build$suffix"
printf 'ready\n'
exec >/dev/null
/usr/bin/head -c 536870913 > "$pkg"
exec </dev/null
[ "$(/usr/bin/sha256sum "$pkg")" = "$hash  $pkg" ]
case "$kind" in
    deb)
        [ "$(/usr/bin/dpkg-deb -W --showformat='${Package} ${Version} ${Architecture}' "$pkg")" = "tcdesk $version $deb_arch" ]
        listing=$(/usr/bin/dpkg-deb -c "$pkg")
        files=$(printf '%s\n' "$listing" | /usr/bin/awk '{sub(/^\./,"",$6); print $6}') ;;
    rpm)
        identity=$(/usr/bin/rpm -qp --qf "$rpm_format" "$pkg")
        check_release "$version" "$build"
        files=$(/usr/bin/rpm -qpl "$pkg")
        requires=$(/usr/bin/rpm -qp --requires "$pkg")
        rpm_variant
        [ "$suffix" = "$5" ] ;;
    arch)
        arch_identity -Qip "$pkg"
        check_release "$version" "$build"
        files=$(/usr/bin/pacman -Qlpq "$pkg") ;;
esac
check_files
installed "$current" ''
[ "$suffix" = "$5" ]
service_state
# ExecStop matches command lines system-wide. Avoid matching this script's
# own argv, and refuse to stop other installations or unrelated processes.
service_child() {
    # sudo can move the service's user session into a different cgroup.
    ancestor=$1
    while [ "$ancestor" -gt 1 ]; do
        if [ "$ancestor" = "$main" ]; then return 0; fi
        ancestor=$(/usr/bin/awk '/^PPid:/ {print $2}' "/proc/$ancestor/status") || return 1
    done
    return 1
}
if [ "$active" = active ]; then
    pids=$(/usr/bin/pgrep -f 'tcdesk -[-]') || [ "$?" = 1 ] || exit 1
    main=$(/usr/bin/systemctl show -p MainPID --value "$unit")
    for pid in $pids; do
        cmd=$(/usr/bin/tr '\000' ' ' < "/proc/$pid/cmdline")
        if [ "/proc/$pid/exe" -ef "$exe" ]; then
            case "${cmd#* }" in
                '--service ') [ "$pid" = "$main" ] && continue ;;
                '--server '*)
                    # The desktop's idle reply covers only its own login UID.
                    server_uid=$(/usr/bin/awk '/^Uid:/ {print $3}' "/proc/$pid/status")
                    [ "$server_uid" = "$PKEXEC_UID" ] && service_child "$pid" && continue ;;
                '--tray ') service_child "$pid" || [ "$(/usr/bin/stat -c %u "/proc/$pid")" = "$PKEXEC_UID" ] || exit 1
                    continue ;;
            esac
        elif [ "/proc/$pid/exe" -ef /usr/bin/sudo ]; then
            case "$cmd" in *" $exe --server "*) service_child "$pid" && continue ;; esac
        fi
        exit 1
    done
fi
was_active=$active was_enabled=$enabled restore=yes
# Maintainer scripts start enabled services, even when deliberately stopped.
if [ "$active" = active ]; then
    /usr/bin/systemctl stop "$unit"
elif [ "$enabled" = enabled ]; then
    /usr/bin/systemctl disable "$unit"
fi
case "$manager" in
    /usr/bin/apt-get) DEBIAN_FRONTEND=noninteractive /usr/bin/apt-get -y --only-upgrade --no-remove install "$pkg" ;;
    /usr/bin/dnf) /usr/bin/dnf -y upgrade "$pkg" ;;
    /usr/bin/zypper) /usr/bin/zypper --non-interactive install "$pkg" ;;
    /usr/bin/pacman) /usr/bin/pacman -U --noconfirm "$pkg" ;;
esac
installed "$version" "$build"
[ "$suffix" = "$5" ]

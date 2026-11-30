set -eu
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077
[ "$(id -u)" = 0 ] || { echo 'Run the printed owner script as root' >&2; exit 1; }
cd /
exec 9>/run/hgl-ai-builder-podman.install.lock
flock -x 9
test -f "$credential" && test -r "$credential" && test -s "$credential"
if ! command -v podman >/dev/null || ! command -v newuidmap >/dev/null; then
    apt-get update
    apt-get install -y podman uidmap
fi
if ! id hgl_build >/dev/null 2>&1; then
    useradd --create-home --shell /usr/sbin/nologin hgl_build
fi
uid=$(id -u hgl_build)
test "$uid" -ne 0
role_home=$(getent passwd hgl_build | cut -d: -f6)
for kind in uid gid; do
    file=/etc/sub${kind}
    if ! awk -F: -v uid="$uid" '($1=="hgl_build" || $1==uid) && $3>=65536 {ok=1} END {exit !ok}' "$file"; then
        first=$(awk -F: 'BEGIN {n=100000} $2+$3>n {n=$2+$3} END {printf "%.0f", n}' "$file")
        usermod "--add-sub${kind}s" "$first-$((first + 65535))" hgl_build
    fi
done
loginctl enable-linger hgl_build
systemctl start "user@$uid.service"
role() {
    runuser -u hgl_build -- env -i HOME="$role_home" USER=hgl_build LOGNAME=hgl_build \
        PATH="$PATH" XDG_RUNTIME_DIR="/run/user/$uid" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=/run/user/$uid/bus" "$@"
}
test "$(role podman info --format '{{.Host.Security.Rootless}}')" = true
role podman image exists "$image" || role podman pull "$image"
# All operations below, including writes under the role home, belong to hgl_build.
for volume in credential work logs; do
    role podman volume create --ignore "hgl-builder-$volume" >/dev/null
    # An existing local volume can itself have bind or network driver options.
    test "$(role podman volume inspect --format '{{.Driver}} {{len .Options}}' "hgl-builder-$volume")" = 'local 0'
done
provision() {
    role podman run --pull=never --rm -i --read-only --http-proxy=false --user 0:0 \
        --cap-drop=all --security-opt=no-new-privileges \
        -v hgl-builder-credential:/etc/hgl-builder:rw --entrypoint /bin/sh \
        "$image" -eu -c "$1" provision "$config" "$hub" "$label"
}
# Validate the staged credential from inside the same network namespace setup.
generation=$(provision 'cd /etc/hgl-builder; umask 077; chmod 700 .; head -c 16385 > hub.next
    test "$(wc -c < hub.next)" -le 16384
    hgl-ai client configure-daemon --builder --check-credential --builder-runtime podman \
        --host "$3" --hub "$2" --token-file /etc/hgl-builder/hub.next >&2
    if ! cmp -s hub.next hub.cred; then
        key=$(mktemp key.XXXXXXXXXXXX); mv -f hub.next "$key"
        ln -sfn "$key" hub.link; mv -Tf hub.link hub.cred
    fi
    key=$(readlink hub.cred)
    for f in key.*; do [ "$f" = "$key" ] || rm -f "$f"; done
    rm -f hub.next
    printf "%s" "$key"' < "$credential")
# Only this opaque, nonsecret generation enters the unit.
case "$generation" in key.[a-zA-Z0-9]* ) ;; *) exit 1 ;; esac
case "$generation" in *[!a-zA-Z0-9.]* ) exit 1 ;; esac
profile="$profile-$generation"
provision 'cd /etc/hgl-builder; umask 077; cat > config.next; mv -f config.next "$1"' <<'HGL_CONFIG'
@CONFIG_TEXT@
HGL_CONFIG
role sh -eu -c '
    dir="$HOME/.config/containers/systemd"
    mkdir -p "$dir"
    unit="$dir/hgl-ai-builder-podman.container"
    sed "s/@PROFILE@/$1/g" > "$unit.next"
    mv -f "$unit.next" "$unit"
' write-quadlet "$profile" <<'HGL_UNIT'
@UNIT_TEXT@
HGL_UNIT
role systemctl --user daemon-reload
running=$(role podman container inspect --format '{{ index .Config.Labels "io.hgl-ai.profile" }}' hgl-ai-builder-podman 2>/dev/null || :)
if [ "$running" != "$profile" ] || ! role systemctl --user is-active --quiet hgl-ai-builder-podman.service; then
    role systemctl --user restart hgl-ai-builder-podman.service
fi

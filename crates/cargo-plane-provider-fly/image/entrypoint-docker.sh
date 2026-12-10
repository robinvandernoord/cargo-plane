#!/bin/sh
# Runs dockerd and sshd, and stops the machine (by exiting) after IDLE_MINUTES
# without SSH connections. Buildx holds one open for a whole build, so long
# builds keep the machine awake. Deploy with `--restart no` so exiting stops
# the machine.
set -eu
: "${IDLE_MINUTES:=15}"

mkdir -p /data/docker /data/ssh /root/.ssh /run/sshd
printf '%s\n' "${SSH_AUTHORIZED_KEYS:?set SSH_AUTHORIZED_KEYS}" > /root/.ssh/authorized_keys
chmod 700 /root/.ssh
chmod 600 /root/.ssh/authorized_keys
for type in ed25519 rsa; do
    key=/data/ssh/ssh_host_${type}_key
    [ -f "$key" ] || ssh-keygen -q -t "$type" -N '' -f "$key"
    ln -sf "$key" "/etc/ssh/ssh_host_${type}_key"
    ln -sf "$key.pub" "/etc/ssh/ssh_host_${type}_key.pub"
done

# The Machine's root disk can survive a hard stop, including stale PID files.
# This entrypoint exclusively owns the daemon and its managed containerd.
rm -f /var/run/docker.pid /var/run/docker/containerd/containerd.pid
# Fly kills a stopping machine soon after TERM, so containers get little time.
dockerd --data-root=/data/docker --host=unix:///var/run/docker.sock --shutdown-timeout=3 &
docker_pid=$!
/usr/sbin/sshd -D -e &
ssh_pid=$!
timer_pid=
cleanup() {
    if [ -n "$timer_pid" ]; then
        kill "$timer_pid" 2>/dev/null || true
    fi
    kill "$docker_pid" "$ssh_pid" 2>/dev/null || true
    # A daemon that hangs must not keep the machine, and its bill, running.
    tries=0
    while kill -0 "$docker_pid" 2>/dev/null && [ "$tries" -lt 20 ]; do
        sleep 1
        tries=$((tries + 1))
    done
    kill -9 "$docker_pid" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 0' INT TERM

idle=0
while :; do
    # A builtin wait lets TERM interrupt the timer immediately so dockerd gets
    # time to shut down before the platform's stop timeout expires.
    sleep 60 &
    timer_pid=$!
    wait "$timer_pid"
    timer_pid=
    kill -0 "$docker_pid" "$ssh_pid" || exit 1
    if [ "$(ss -Htn state established '( sport = :2222 )' | wc -l)" -gt 0 ]; then
        idle=0
    else
        idle=$((idle + 1))
    fi
    if [ "$idle" -ge "$IDLE_MINUTES" ]; then
        echo "no SSH connections for $IDLE_MINUTES minutes, stopping"
        exit 0
    fi
done

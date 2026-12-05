static const char* INIT_SCRIPT = R"__UML4T_INIT__(#!/bin/sh
# UML4T guest init: runs as PID 1 inside the User-Mode Linux guest.
# See patches/README.md ("0001") for why this exists.
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export HOME=/root
export TERM="${TERM:-xterm-256color}"
export LANG=C.UTF-8
umask 022

mkdir -p /proc /sys /dev /tmp /run /root /dev/pts /dev/shm /sys/fs/cgroup
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t devtmpfs devtmpfs /dev 2>/dev/null
mount -t devpts devpts /dev/pts 2>/dev/null
mount -t tmpfs -o mode=1777,nosuid,nodev tmpfs /dev/shm 2>/dev/null
mount -t cgroup2 none /sys/fs/cgroup 2>/dev/null

# Robust fallback for hosts/configs where devtmpfs is unavailable.
[ -e /dev/null ]    || mknod -m 666 /dev/null    c 1 3
[ -e /dev/zero ]    || mknod -m 666 /dev/zero    c 1 5
[ -e /dev/tty ]     || mknod -m 666 /dev/tty     c 5 0
[ -e /dev/console ] || mknod -m 600 /dev/console c 5 1
[ -e /dev/random ]  || mknod -m 666 /dev/random  c 1 8
[ -e /dev/urandom ] || mknod -m 666 /dev/urandom c 1 9

mount -t tmpfs tmpfs /tmp 2>/dev/null
mount -t tmpfs tmpfs /run 2>/dev/null

# Opt-in fast I/O mode (backend.fast_io=1). Skip atime writes on the root disk
# and keep apt's package cache in RAM. Journal-off is intentionally not used.
if grep -q 'uml4t.fast_io=1' /proc/cmdline; then
  mount -o remount,noatime,nodiratime / 2>/dev/null
  mkdir -p /var/cache/apt/archives
  mount -t tmpfs -o mode=0755,nosuid,nodev tmpfs /var/cache/apt/archives 2>/dev/null
  echo "  fast I/O: noatime, apt cache in tmpfs"
fi

# Hostname comes from the manager as uml4t.hostname=<device model>.
HOST=$(sed -n 's/.*uml4t\.hostname=\([^ ]*\).*/\1/p' /proc/cmdline)
[ -z "$HOST" ] && HOST=uml
echo "$HOST" > /proc/sys/kernel/hostname 2>/dev/null
grep -q "[[:space:]]$HOST\$" /etc/hosts 2>/dev/null || \
  echo "127.0.1.1 $HOST" >> /etc/hosts 2>/dev/null

# The manager passes the host's IPv4 resolvers because Android has no
# /etc/resolv.conf and gvproxy's built-in DNS cannot discover them.
DNS=$(sed -n 's/.*uml4t\.dns=\([^ ]*\).*/\1/p' /proc/cmdline)
write_resolv() {
  # The Ubuntu base ships this as a symlink into /run/systemd/resolve, which
  # does not survive our fresh tmpfs on /run. Writing through it makes `:` fail,
  # kills PID 1 and panics the guest.
  rm -f /etc/resolv.conf 2>/dev/null
  : > /etc/resolv.conf
  if [ -n "$DNS" ]; then
    for ns in $(echo "$DNS" | tr ',' ' '); do
      [ -n "$ns" ] && echo "nameserver $ns" >> /etc/resolv.conf
    done
  else
    printf 'nameserver 8.8.8.8\nnameserver 8.8.4.4\n' >> /etc/resolv.conf
  fi
  # Fail over quickly instead of waiting five seconds on an unreachable NS.
  echo "options timeout:1 attempts:2" >> /etc/resolv.conf
}

ip link set lo up 2>/dev/null
write_resolv

# Optional second disk (UML ubd1) becomes persistent /data.
if [ -b /dev/ubdb ]; then
  mkdir -p /data
  mount -t ext4 /dev/ubdb /data 2>/dev/null && echo "  data disk mounted at /data"
fi

# --- userspace networking -------------------------------------------------
# The manager starts gvproxy and passes vec0:transport=bess,... on the kernel
# command line. BusyBox supplies ip/udhcpc because the Ubuntu base is minimal.
if [ -e /sys/class/net/vec0 ]; then
  ip link set vec0 up 2>/dev/null
  cat >/run/udhcpc.script <<'EOF'
#!/bin/sh
case "$1" in
  deconfig)
    ip -4 addr flush dev "$interface" 2>/dev/null
    ;;
  bound|renew)
    ip -4 addr flush dev "$interface" 2>/dev/null
    # gvproxy's subnet is always 192.168.127.0/24. BusyBox versions disagree
    # on whether $subnet is a prefix or a dotted mask, so do not use it.
    ip -4 addr add "$ip/24" dev "$interface" 2>/dev/null
    if [ -n "$router" ]; then
      ip route replace default via "$router" dev "$interface" 2>/dev/null
    fi
    ;;
esac
exit 0
EOF
  chmod +x /run/udhcpc.script
  if command -v udhcpc >/dev/null 2>&1; then
    udhcpc -i vec0 -q -n -t 4 -T 1 -s /run/udhcpc.script >/run/udhcpc.log 2>&1 || true
  fi
  # gvproxy forwards SSH to its DeviceIP (192.168.127.2), so never keep a
  # different DHCP address. Its default subnet is fixed; force that lease.
  if ! ip -4 addr show dev vec0 2>/dev/null | grep -q 'inet 192\.168\.127\.2/'; then
    ip -4 addr flush dev vec0 2>/dev/null
    ip -4 addr add 192.168.127.2/24 dev vec0 2>/dev/null
    ip route replace default via 192.168.127.1 dev vec0 2>/dev/null
  fi
  NETADDR=$(ip -4 addr show dev vec0 2>/dev/null | awk '/inet /{print $2; exit}')
  echo "  network: ${NETADDR:-vec0 up (no lease)}"
else
  echo "  network: disabled"
fi

# --- sshd -----------------------------------------------------------------
# Dropbear is baked into the base by setup; no systemd or package manager is
# needed at boot. The manager forwards 127.0.0.1:<port> to this guest :22.
if [ -x /usr/sbin/dropbear ] && [ -x /usr/bin/dropbearkey ]; then
  mkdir -p /etc/dropbear /run
  # The base image was unpacked by an unprivileged Android uid, so these files
  # are not owned by guest root. Dropbear refuses public-key auth in that case.
  chown 0:0 /root 2>/dev/null || true
  if [ -d /root/.ssh ]; then
    chown -R 0:0 /root/.ssh 2>/dev/null || true
    chmod 0700 /root/.ssh 2>/dev/null || true
    chmod 0600 /root/.ssh/authorized_keys 2>/dev/null || true
  fi
  [ -s /etc/dropbear/dropbear_ed25519_host_key ] || \
    dropbearkey -t ed25519 -f /etc/dropbear/dropbear_ed25519_host_key >/dev/null 2>&1
  [ -s /etc/dropbear/dropbear_rsa_host_key ] || \
    dropbearkey -t rsa -s 2048 -f /etc/dropbear/dropbear_rsa_host_key >/dev/null 2>&1
  if [ -s /etc/dropbear/dropbear_ed25519_host_key ] && \
     [ -s /etc/dropbear/dropbear_rsa_host_key ]; then
    (
      while :; do
        /usr/sbin/dropbear -F -p 22 \
          -r /etc/dropbear/dropbear_ed25519_host_key \
          -r /etc/dropbear/dropbear_rsa_host_key \
          -P /run/dropbear.pid -E >>/run/dropbear.log 2>&1
        sleep 1
      done
    ) &
    echo "  ssh: root@guest port 22 (password: root)"
  fi
fi

# --- Docker ----------------------------------------------------------------
# There is no systemd here. Install a wrapper that starts dockerd on the first
# `docker` command (Docker is often installed after the guest has booted), and
# also start the daemon at boot when it was installed before boot.
if [ ! -e /usr/local/bin/docker ]; then
  cat > /usr/local/bin/docker <<'EOF'
#!/bin/sh
if [ ! -x /usr/bin/docker ]; then
  echo "Docker is not installed. Run: apt-get update && apt-get install -y docker.io" >&2
  exit 127
fi
if [ ! -S /var/run/docker.sock ]; then
  if ! command -v dockerd >/dev/null 2>&1; then
    echo "dockerd is missing; reinstall docker.io" >&2
    exit 127
  fi
  mkdir -p /var/log /run
  nohup dockerd >/var/log/dockerd.log 2>&1 &
  i=0
  while [ ! -S /var/run/docker.sock ] && [ "$i" -lt 150 ]; do
    sleep 0.2
    i=$((i + 1))
  done
  if [ ! -S /var/run/docker.sock ]; then
    echo "dockerd did not start; see /var/log/dockerd.log" >&2
    exit 1
  fi
fi
exec /usr/bin/docker "$@"
EOF
  chmod 0755 /usr/local/bin/docker
fi
if command -v dockerd >/dev/null 2>&1; then
  mkdir -p /var/log /run
  nohup dockerd >/var/log/dockerd.log 2>&1 &
fi

memtotal() {
  while read -r k v rest; do
    if [ "$k" = "MemTotal:" ]; then echo "$((v / 1024)) MiB"; return; fi
  done < /proc/meminfo
}

. /etc/os-release 2>/dev/null
echo
printf '\033[38;5;81m  ╭──────────────────────────────────────────────╮\033[0m\n'
printf '\033[38;5;81m  │\033[0m  %s\n' "${PRETTY_NAME:-Ubuntu 26.04}"
printf '\033[38;5;81m  │\033[0m  kernel %s\n' "$(uname -r)"
printf '\033[38;5;81m  │\033[0m  %s\n' "$(uname -n) · $(uname -m) · $(nproc) cpu(s) · $(memtotal)"
printf '\033[38;5;81m  ╰──────────────────────────────────────────────╯\033[0m\n'
echo "  default login:   root / root   (change it with 'passwd')"
echo "  log out:         exit           shut down: poweroff -f"
echo

# getty/login, respawned after logout (like /etc/inittab ::respawn:).
# Without this loop, "exit" would terminate PID 1 and kill the guest.
cd /root 2>/dev/null || cd /
while :; do
  /sbin/agetty --noclear tty0 xterm-256color
done
)__UML4T_INIT__";

static const char* POWEROFF_SCRIPT = R"__UML4T_POFF__(#!/bin/sh
# UML4T patch 0002: Ubuntu's /sbin/poweroff expects systemd as PID 1.
# Issue the kernel reboot syscall directly, after flushing the filesystem.
# The syscall number is substituted at setup time per guest architecture.
sync
exec perl -e 'syscall(@U4T_REBOOT_NR@, 0xfee1dead, 672274793, 0x4321fedc, 0)'
)__UML4T_POFF__";

static const char* REBOOT_SCRIPT = R"__UML4T_RBT__(#!/bin/sh
# UML4T patch 0002: reboot the UML guest via the kernel syscall.
# The syscall number is substituted at setup time per guest architecture.
sync
exec perl -e 'syscall(@U4T_REBOOT_NR@, 0xfee1dead, 672274793, 0x01234567, 0)'
)__UML4T_RBT__";

static const char* BASHRC_SCRIPT = R"__UML4T_RC__(# UML4T patch 0003: colored guest shell theme (appended to /root/.bashrc).
export PS1='\[\e[38;5;42m\]\u@\h\[\e[0m\]:\[\e[38;5;81m\]\w\[\e[0m\]# '
export HISTFILE=/root/.bash_history
export HISTSIZE=2000
alias ls='ls --color=auto'
alias grep='grep --color=auto'
alias ll='ls -lah'
)__UML4T_RC__";

static const char* NET_SCRIPT = R"__U4T_NET__(#!/bin/sh
# Bring up the UML vec0 interface with the same static lease as /init.
[ -e /sys/class/net/vec0 ] || exit 0
ip link set vec0 up 2>/dev/null
mkdir -p /run
cat >/run/udhcpc.script <<'EOF'
#!/bin/sh
case "$1" in
  deconfig) ip -4 addr flush dev "$interface" 2>/dev/null ;;
  bound|renew)
    ip -4 addr flush dev "$interface" 2>/dev/null
    ip -4 addr add "$ip/24" dev "$interface" 2>/dev/null
    [ -n "$router" ] && ip route replace default via "$router" dev "$interface" 2>/dev/null
    ;;
esac
exit 0
EOF
chmod +x /run/udhcpc.script
if command -v udhcpc >/dev/null 2>&1; then
  udhcpc -i vec0 -q -n -t 4 -T 1 -s /run/udhcpc.script >/run/udhcpc.log 2>&1 || true
fi
if ! ip -4 addr show dev vec0 2>/dev/null | grep -q 'inet 192\.168\.127\.2/'; then
  ip -4 addr flush dev vec0 2>/dev/null
  ip -4 addr add 192.168.127.2/24 dev vec0 2>/dev/null
  ip route replace default via 192.168.127.1 dev vec0 2>/dev/null
fi

# Base ships resolv.conf as a symlink into /run/systemd/resolve, which is
# absent here. Write the host resolvers passed on the kernel command line.
DNS=$(sed -n 's/.*uml4t\.dns=\([^ ]*\).*/\1/p' /proc/cmdline)
rm -f /etc/resolv.conf 2>/dev/null
: > /etc/resolv.conf
if [ -n "$DNS" ]; then
  for ns in $(echo "$DNS" | tr ',' ' '); do
    [ -n "$ns" ] && echo "nameserver $ns" >> /etc/resolv.conf
  done
else
  printf 'nameserver 8.8.8.8\nnameserver 8.8.4.4\n' >> /etc/resolv.conf
fi
echo "options timeout:1 attempts:2" >> /etc/resolv.conf
exit 0
)__U4T_NET__";

static const char* NET_UNIT = R"__U4T_NU__([Unit]
Description=UML4T guest networking (vec0 over BESS)
After=network-pre.target
Before=network-online.target

[Service]
Type=oneshot
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ExecStart=/usr/local/sbin/u4t-net
RemainAfterExit=yes

[Install]
WantedBy=multi-user.target
)__U4T_NU__";

static const char* DROPBEAR_UNIT = R"__U4T_DB__([Unit]
Description=UML4T Dropbear SSH server
After=network-online.target u4t-net.service
Wants=network-online.target

[Service]
Type=simple
ExecStartPre=/bin/mkdir -p /etc/dropbear
ExecStartPre=/bin/sh -c '[ -s /etc/dropbear/dropbear_ed25519_host_key ] || /usr/bin/dropbearkey -t ed25519 -f /etc/dropbear/dropbear_ed25519_host_key >/dev/null 2>&1'
ExecStart=/usr/sbin/dropbear -F -p 22
Restart=always
RestartSec=1

[Install]
WantedBy=multi-user.target
)__U4T_DB__";

static const char* DOCKER_UNIT = R"__U4T_DK__([Unit]
Description=UML4T Docker daemon (installed inside the guest)
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/bin/dockerd
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
)__U4T_DK__";


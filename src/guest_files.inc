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

# Hostname comes from the manager as uml4t.hostname=<device model>.
HOST=$(sed -n 's/.*uml4t\.hostname=\([^ ]*\).*/\1/p' /proc/cmdline)
[ -z "$HOST" ] && HOST=uml
echo "$HOST" > /proc/sys/kernel/hostname 2>/dev/null
grep -q "[[:space:]]$HOST\$" /etc/hosts 2>/dev/null || \
  echo "127.0.1.1 $HOST" >> /etc/hosts 2>/dev/null

# Optional second disk (UML ubd1) becomes persistent /data.
if [ -b /dev/ubdb ]; then
  mkdir -p /data
  mount -t ext4 /dev/ubdb /data 2>/dev/null && echo "  data disk mounted at /data"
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
  echo
  echo "  session ended - restarting login"
  sleep 1
done
)__UML4T_INIT__";

static const char* POWEROFF_SCRIPT = R"__UML4T_POFF__(#!/bin/sh
# UML4T patch 0002: Ubuntu's /sbin/poweroff expects systemd as PID 1.
# Issue the kernel reboot syscall directly, after flushing the filesystem.
sync
exec perl -e 'syscall(142, 0xfee1dead, 672274793, 0x4321fedc, 0)'
)__UML4T_POFF__";

static const char* REBOOT_SCRIPT = R"__UML4T_RBT__(#!/bin/sh
# UML4T patch 0002: reboot the UML guest via the kernel syscall.
sync
exec perl -e 'syscall(142, 0xfee1dead, 672274793, 0x01234567, 0)'
)__UML4T_RBT__";

static const char* BASHRC_SCRIPT = R"__UML4T_RC__(# UML4T patch 0003: colored guest shell theme (appended to /root/.bashrc).
export PS1='\[\e[38;5;42m\]\u@\h\[\e[0m\]:\[\e[38;5;81m\]\w\[\e[0m\]# '
export HISTFILE=/root/.bash_history
export HISTSIZE=2000
alias ls='ls --color=auto'
alias grep='grep --color=auto'
alias ll='ls -lah'
)__UML4T_RC__";


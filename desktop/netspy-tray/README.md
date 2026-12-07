# NetSpy desktop agent (tray)

A small tray client that turns a Linux desktop into a NetSpy agent. It lives in
the system tray, samples the machine and **pushes** the result to a NetSpy
dashboard. Nothing listens on the desktop: the dashboard is the only direction,
so no port has to be opened in a firewall.

It sends **the same full data set as the Linux container agent** - this is a 1:1
port of `app/agent.py`, not a reduced view:

| Data | Source |
| --- | --- |
| Host rate (rx/tx per interface) | `/proc/net/dev`, uplink from the default route |
| Network per process | `ss -tinpe`, cumulative socket counters (`bytes_received` / `bytes_acked`), delta per socket inode |
| Connections per process | `ss -tinpe`, sockets in state ESTAB |
| CPU per process | `/proc/<pid>/stat` (utime+stime), 10 s ring, EMA, scaled like `top` |
| RAM per process | `/proc/<pid>/status` `VmRSS` |
| Disk I/O per process | `/proc/<pid>/io` `read_bytes` / `write_bytes` |
| Fill levels | `/proc/1/mounts` + `statvfs`, with the mount hierarchy |
| Host CPU / RAM | `/proc/stat`, `/proc/meminfo` (`MemTotal - MemAvailable`) |
| Process table | `/proc` |

Rate caps, EMA smoothing (`0.5`), decay (`6 s`), the 10 second rings and the
`rest` row (kernel/UDP traffic without a socket) are identical to the agent, so
the numbers match a container agent on the same host.

## Install

```sh
cargo build --release          # needs libdbus-1-dev + pkg-config
install -m 755 target/release/netspy-tray ~/.local/bin/netspy-tray
```

Runtime depends on `libdbus-1-3` (StatusNotifierItem over D-Bus - no GTK). It
runs on Cinnamon, XFCE, KDE and GNOME with the AppIndicator extension.

## Configuration

`~/.config/netspy/tray.conf` (`key = value`, created on first start):

```ini
dashboard = "http://192.168.2.101:8090"
token     = "..."      # AGENT_TOKEN of the NetSpy container
hostname  = ""         # empty = system hostname
uplink    = ""         # empty = default route, then br0/bond0, then eth*/enp*
interval  = 2          # seconds between pushes
```

## Permissions

Some counters are root-only. `netspy-tray --check` reports every row and says
what is missing; the tray menu shows the same list ("Permissions", "Help").

```sh
sudo setcap cap_sys_ptrace,cap_dac_read_search+ep ~/.local/bin/netspy-tray
```

* `cap_sys_ptrace` - `/proc/<pid>/io` and the socket owners of other users
  (disk I/O and network rows for system services). Without it only your own
  processes get rows.
* Without `ss` (`iproute2`) there is no network per process at all - the traffic
  then shows up in the `rest` row only.

## Tray menu

* Status and last push, CPU/RAM, rx/tx, per-process counters, dashboard version
* **Permissions** - every check with a hint for the missing one
* **Help / troubleshooting** - the same hints as a menu page
* **Start / stop / restart the agent** - pause and resume the pushing loop
* **Autostart** - writes/removes `~/.config/autostart/netspy-tray.desktop`
* **Open dashboard**, **Open config**, **Push now**, **Quit**

## Command line

```sh
netspy-tray            # start the tray (single instance)
netspy-tray --check    # permission checks, exit 1 if something is missing
netspy-tray --once     # print the payload that would be pushed
netspy-tray --push     # push once, print the dashboard's answer
netspy-tray --config   # print the config path and content
```

# SsdWriteMon

A small Windows 11 tray app that warns you when an application writes too much
to disk — by default, more than **50 GiB within 60 minutes**.

Made by Claude Opus 5.5/5.6 :-)

<img width="926" height="613" alt="image" src="https://github.com/user-attachments/assets/b7f9e24e-5b71-4e45-ac04-8c938cf49f56" />

## How it works

It counts only writes to SSDs. An event trace (ETW, the
Microsoft-Windows-Kernel-File provider, as Resource Monitor uses) reports
every write with its process and file. Writes to volumes on drives without
seek penalty (SSDs) are counted; hard disks, USB hard disks, network shares,
pipes and the like are not. Drives whose type Windows can't tell (such as some
USB sticks), and writes to files that were already open when the trace started
and so can't be placed on a drive, are counted, to be safe. Each
cached write is logged once on the fast path and, when that can't take it,
again on the IRP path; the repeat is skipped.

Since Windows 11 22H2, files copied with the Windows copy functions (Total
Commander, Explorer, robocopy, …) are written by the kernel, in the name of
the *System* process. Such writes are charged to the program that opened the
file, i.e. the one copying. What stays under *System* are its own files, and
files that were already open when the trace started.

If the trace can't start, the app reads each process's cumulative write
counter instead (`GetProcessIoCounters`, the same number Task Manager's
"I/O write bytes" column shows), which covers all drives and network shares,
says so on the Activity tab and tries the trace again every minute. A trace
that is stopped from outside while the app runs is restarted. If Windows drops
trace events because they come faster than they can be read, or writes were
missed during a restart, the Activity tab says that the totals may be too low.

Every 2 seconds the growth is added to a rolling per-application window.
Processes with the same executable name are summed, and writes by processes
that have already exited still count until they age out of the window.

The path of each writing process, the programs that started it, its command
line and its file's version information are recorded while it runs, so you can
still tell what it was after an installer has deleted it from its temporary
folder. A process that exits within about a second may be gone before its
command line and version information are read; path and starter are known
anyway. All this is kept in memory only, not in the log.

CPU cost, measured on an i7-13700HX while writing 5 GiB to an SSD and a USB
hard disk (433,000 writes in about 50 s): the trace used 0.3 % of one core
(about 0.2 µs per write; a burst of 100,000 small writes per second would
take about 2 %), the write counters 0.8 % (5–15 ms per reading, as they open
every process). Neither slowed down the writing program measurably.

When an application goes over the limit you get a Windows notification and a
line in `alerts.log` (the oldest lines are dropped once it passes 512 KiB).

Windows only shows notifications from apps it knows, so on start the app
creates a Start-menu shortcut, *SSD Write Monitor*, that declares its
notification identity and icon. Notifications then appear as
"SSD Write Monitor", and the app gets its own switch in *Settings → System →
Notifications*. The very first notification after the shortcut is created can
be dropped while Windows registers it. If the shortcut can't be created, or
you set `sender = "powershell"` in the settings, notifications are sent as
"Windows PowerShell" instead.

The same app is not alerted again until the cooldown
(15 min by default) has passed.

Notes:

- Neither method sees writes through memory-mapped files (they reach the
  disk as paging I/O, without the writing process).
- The tray app always runs with administrator rights, because without them
  it could only read the logged-in user's own processes: services (Windows
  Update, Defender, Search indexing, database servers, …) and other users'
  processes would be invisible. See "Administrator rights" below.
- With the write counters (the fallback), a process that starts and exits
  between two samples is not seen.

## Window

Click the tray icon (or start the app from the Start menu) to open the
window. Closing it only hides it; the monitor keeps running in the tray. The
title bar shows the version you are running.

- **Activity**: the total write rate of all processes over the last few
  minutes, and a table of every application that wrote inside the
  measurement window: the program that started it ("+2": and two others),
  number of processes, bytes written, average and current rate, share of the
  alert limit and status. Click a column header to sort. Apps over the limit
  are red, ignored apps grey. Double-click an app for details of its
  processes: path, start and exit time, who started them, and what their files
  say about themselves. Right-click it to ignore it (or stop ignoring it), or
  to open the file's properties while it exists.
- **Alerts**: the alert history, newest first, with buttons to refresh, open
  the log file and clear the history.
- **Settings**: the alert limit, time window, repeat interval, how often
  counters are read, the notification sender, **Start with Windows** and the
  list of ignored applications. **Save** writes `config.toml`; the monitor
  applies it within a few seconds.

## Tray icon

The SSD icon gets a red dot while an app is over the limit, and turns grey
while alerts are paused. Left-click opens the window; the right-click menu has **Open SSD
Write Monitor**, **Pause alerts**, **Start with Windows** and **Exit**.

## Administrator rights

When you start the app normally (Start menu, double-click), it restarts
itself with administrator rights: through the **Start with Windows** task if
that is on, otherwise by asking for administrator permission (UAC prompt).

Windows skips programs that need administrator rights when it starts the
usual Run-key entries at logon, so **Start with Windows** creates a Task
Scheduler task instead, *SsdWriteMon (your user name)*. It starts the app at
your logon "with highest privileges" and without a prompt, with no time
limit and also on battery.

## Settings

Normally changed on the **Settings** tab. They are stored in
`%APPDATA%\SsdWriteMon\config.toml`, created on first run, which you can
also edit by hand:

```toml
whitelist = []            # e.g. ["steam.exe", "backup.exe"]: never alerted

[alert]
enabled = true
amount_gib = 50.0         # alert when an app writes this much ...
interval_minutes = 60     # ... within this many minutes
cooldown_minutes = 15     # minimum gap between alerts for the same app
sender = "app"            # or "powershell" if notifications don't show up

[monitor]
sample_seconds = 2        # how often the totals are updated
```

## Install

Run `SsdWriteMon-<version>-x64.msi` (see below for building it). It installs
for all users into `C:\Program Files\SSD Write Monitor` and adds **SSD Write
Monitor** to the Start menu. On a fresh install, an Options page offers
**Start SSD Write Monitor when I sign in to Windows** (checked by default),
which sets up the elevated logon task for you, the user installing; other
users can turn it on in the app's Settings. Upgrades keep the current choice.
Upgrading: run a newer MSI. A running copy is
closed first and can be restarted from the last page. Uninstall from Settings →
Apps. That also deletes every user's "Start with Windows" task. Settings and
the alert log in `%APPDATA%\SsdWriteMon` are kept.

The MSI is not signed, so Windows SmartScreen may warn about an unknown
publisher.

## Build and run

```powershell
cargo build --release
.\target\release\ssd-writemon.exe
```

The icon artwork is `res\chip.png` (512 px), scaled down by the build for
48, 64, 128 and 256 px. The small sizes, 16, 20, 24 and 32 px, are the same
chip redrawn on the pixel grid (`res\chip <size>.png`), made by
`res\draw_small_icons.py`; edit them by hand or change the script.

`examples\etw_probe.rs` is the benchmark used for the CPU figures above
(`cargo build --release --example etw_probe`; see the comment at its top).

Some tests need administrator rights and are skipped by default. From an
admin terminal (they share one trace session, so one at a time):

```powershell
cargo test -- --ignored --test-threads=1
```

### Building the installer

```powershell
.\installer\build.ps1              # release build + target\installer\SsdWriteMon-<version>-x64.msi
.\installer\build.ps1 -SkipCargo   # package the existing release exe
```

Needs the .NET SDK. The script installs the WiX Toolset v7 (`dotnet tool
install --global wix`) and its UI and Util extensions on first use. WiX v7
also requires its Open Source Maintenance Fee EULA to be accepted once per
machine (`wix eula accept wix7`; terms at <https://wixtoolset.org/osmf/>).

Each build gets a new product code, so installing a rebuilt MSI upgrades the
installed one even at the same version. Running the *same* MSI file again
offers repair/remove instead. The package source is `installer\SsdWriteMon.wxs`.

Notes on how the package works:

- The Start-menu shortcut carries the app's notification identity
  (AppUserModelID), so the app doesn't create its own per-user shortcut when
  installed.
- Before replacing or removing the exe, the installer runs the packaged exe
  with `--close-running` (as SYSTEM). It sets a system-wide event that every
  running copy, in any user session, waits on. Copies quit cleanly and remove
  their tray icon, and any copy still running after 10 s is ended. This does
  not depend on Restart Manager, which policy can turn off
  (`DisableAutomaticApplicationShutdown`).
- If "Start with Windows" points at another copy of the exe (e.g. a
  development build), the installed copy asks for administrator rights once
  and re-points the task to itself.

Command-line options (the release build has no console window of its own;
these print to the terminal you start them from):

| Option | Meaning |
| --- | --- |
| *(none)* | run in the tray (with administrator rights) |
| `--watch` | print top writers and alerts to the console (from an admin terminal to see all processes) |
| `--test` | sample write counters 5 times and exit |
| `--print-config` | write a default config file and exit; an existing one is left unchanged |
| `--notify-test` | send a test notification and exit |
| `--uninstall` | remove the Start-menu shortcut and the logon task |
| `--config <path>` | use another config file (the log goes next to it); not passed on to the **Start with Windows** task |

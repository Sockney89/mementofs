# mementofs-ui

Experimental, tray-launched graph viewer for MementoFS. It is a read-only
window into the daemon's graph: every query is an aggregate or a bounded page,
and note reads never touch access counts or TTLs.

## Run

```sh
cargo run -p mementofs-ui -- --data-dir <DIR>
```

- `--data-dir <DIR>` (or `MEMENTOFS_DATA_DIR`) selects the daemon to connect
  to; the platform default is used otherwise.
- `--minimized` starts hidden in the system tray (useful for autostart).
- Closing the window hides it to the tray; the tray menu has Show graph and
  Quit.
- One viewer runs per data directory (a `ui.lock` file in the data directory).

The daemon must be running, or use **Start daemon** in the toolbar. If the
running daemon predates the graph RPCs, the viewer reports
`daemon unavailable: Method not found`; restart the daemon from the same build.

## Autostart

There is no built-in toggle. To start the viewer with the session, point the
OS startup mechanism at the executable with `--minimized`.

Windows - a shortcut in the startup folder:

1. `Win+R`, type `shell:startup`, Enter.
2. Create a shortcut to `mementofs-ui.exe`.
3. In the shortcut's properties, append `--minimized` to the target, e.g.
   `"D:\path\to\mementofs-ui.exe" --minimized`.

Or the registry equivalent:

```powershell
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
Set-ItemProperty $run -Name 'MementoFS Graph' -Value '"D:\path\to\mementofs-ui.exe" --minimized'
# remove with: Remove-ItemProperty $run -Name 'MementoFS Graph'
```

macOS/Linux: add the equivalent `mementofs-ui --minimized` entry to your
session's autostart mechanism (`~/.config/autostart/*.desktop` on most Linux
desktops, a LaunchAgent on macOS).

## Status

Compile-verified and smoke-tested; the layout and interaction behavior is
still experimental.

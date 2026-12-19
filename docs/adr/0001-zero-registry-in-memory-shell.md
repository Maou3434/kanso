# ADR-0001: Zero-Registry, Pure In-Memory Windows Shell Customization

- **Status**: Accepted
- **Date**: 2026-12-10

## Context

Traditional Windows taskbar replacements and shell tweaks write to `StuckRects3`, `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, or inject DLLs into `explorer.exe`. A crash, OS update, or abrupt termination (`TerminateProcess` / Task Manager End Task) can leave the user's shell permanently broken or trigger antivirus/SmartScreen flags.

## Decision

Kanso enforces a strict **Zero-Registry, Zero-Injection** invariant:

1. All native taskbar visibility (`ShowWindow(SW_HIDE/SW_SHOW)`) and screen work-area reservation (`SPI_SETWORKAREA` with `SPIF_SENDCHANGE` only, never `SPIF_UPDATEINIFILE`) occur strictly in memory.
2. User preferences (such as `taskbar_order.txt`) live exclusively in user-space `%LOCALAPPDATA%\Kanso\`.
3. A passive out-of-process recovery watchdog (`--watchdog`) blocks in the Windows kernel (`0%` CPU) and restores `Shell_TrayWnd` + work area if `kanso-daemon` terminates abnormally.

## Consequences

- **Positive**: Safe across Windows 10/11 updates, zero persistent OS mutation, clean instant recovery on crash or exit.
- **Negative / Tradeoffs**: Kanso must implement its own window grouping, hover previews, and shortcut dispatch rather than relying on injected Explorer internals.
- **Enforcement**: `scripts/check-registry-guard.ps1` (pre-commit hook + CI) mechanically rejects any forbidden Win32 Registry API or `SPIF_UPDATEINIFILE` reference across the entire workspace.

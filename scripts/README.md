# Host supervisor

`host-supervisor.ps1` is a Windows-only convenience wrapper around
`hotspike/target/debug/host.exe`. It is for the failure cases the in-process
loader cannot handle:

- a foreign worker panic that aborts the host;
- a framework/host/Cargo.lock change that requires a process restart;
- a host that exits unexpectedly during development.

It is **not** a hot-reload implementation. Each restart creates a new process,
rebinds the listener, and loses in-memory host state. The normal reload path is
still the in-process cdylib swap.

## Use

From this directory:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\host-supervisor.ps1
```

Or with a different loopback address:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\host-supervisor.ps1 -Address 127.0.0.1:3112
```

`HOTSPIKE_ADDR` is used when `-Address` is not supplied, and defaults to
`127.0.0.1:3111`. The script starts from the repository root and looks only at
`target\debug\host.exe`; if that file is missing it runs `cargo build -p host`.

The host's stdout/stderr are shown in the console and appended to
`scripts\host-supervisor.log` as UTF-8.

## Restart behavior

- Initial restart delay: 250 ms.
- Then 500 ms, 1 s, 2 s, capped at 5 s.
- A run lasting at least 10 s resets the delay to 250 ms.
- Ctrl+C is an intentional stop: the supervisor does not restart.
- `-Once` runs exactly one host process and exits with its code; use it for a
  smoke test. A `-Once` launch and Ctrl+C stop were exercised locally.

The supervisor never elevates and never kills processes by name. It relies on
the console's normal Ctrl+C delivery to the child; the script itself only owns
the host process it launched.

## Limitations

- There is no listener handoff; a restart briefly drops requests and loses
  in-memory host state.
- On Windows, a foreign panic can terminate the host before any Rust destructor
  runs; the supervisor sees the exit code but cannot recover the dead process.
- The log is append-only and is not rotated.
- This is a development supervisor, not a production process manager.
